//! ACP tool-call, plan and compaction mapping against the real fake agent over
//! stdio (ADR-0147 decision 6, ticket #1593): the Backend read model plus the
//! card surfaces it renders through.

use std::time::Duration;

use serde_json::{Value, json};

use crate::acp::client::AcpClient;
use crate::acp::session::AcpSessionStore;
use crate::backend::types::{CreateSessionInput, Location, SessionStatus};
use crate::backend::{
    Backend, CompactionReason, CompactionStatus, ContentBlock, FileAction, MessageRole, Part,
    ServerLifecycle, SessionTranscript, ToolDetail, ToolKind, ToolOutput, ToolStatus,
};
use crate::feishu::card::CardState;
use crate::feishu::card::shell::CardBuilder;
use crate::feishu::card::tool_render::ToolPanel;

use super::agent::{FakeAcpAgent, config_with_args, update};
use super::wait_until;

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

async fn prompt(client: &AcpClient, session_id: &str, message_id: &str) {
    client
        .prompt(
            session_id,
            "do the work",
            &[],
            &[],
            None,
            None,
            None,
            Some(message_id),
        )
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

fn prompt_args(updates: &[Value]) -> Vec<String> {
    let mut args = Vec::new();
    for value in updates {
        args.push("--prompt-update".to_string());
        args.push(update(value.clone()));
    }
    args
}

async fn run_updates(updates: &[Value]) -> (FakeAcpAgent, SessionTranscript) {
    let fake = FakeAcpAgent::new();
    let args = prompt_args(updates);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    prompt(&client, &session_id, "msg_anchor").await;
    wait_idle(&client, &session_id).await;
    let transcript = client.transcript(&session_id).await.expect("transcript");
    (fake, transcript)
}

fn tool_calls(transcript: &SessionTranscript) -> Vec<&crate::backend::ToolCall> {
    transcript
        .messages
        .iter()
        .flat_map(|message| message.parts.iter())
        .filter_map(|part| match part {
            Part::Tool(call) => Some(call),
            _ => None,
        })
        .collect()
}

fn tool_call<'a>(transcript: &'a SessionTranscript, call_id: &str) -> &'a crate::backend::ToolCall {
    tool_calls(transcript)
        .into_iter()
        .find(|call| call.identity.call_id == call_id)
        .unwrap_or_else(|| panic!("tool call `{call_id}` missing"))
}

fn tool_update(id: &str, kind: &str, status: &str, name: &str, extra: Value) -> Value {
    let mut update = json!({
        "sessionUpdate": "tool_call",
        "toolCallId": id,
        "title": format!("Title for {id}"),
        "name": name,
        "kind": kind,
        "status": status,
        "locations": [{ "path": format!("/work/{id}.rs"), "line": 7 }],
    });
    if let Value::Object(extra) = extra
        && let Some(body) = update.as_object_mut()
    {
        body.extend(extra);
    }
    update
}

#[tokio::test]
async fn tool_call_maps_every_kind_title_status_and_locations() {
    let kinds = [
        ("call_read", "read", "read_file", ToolKind::Read),
        ("call_edit", "edit", "edit_file", ToolKind::Edit),
        ("call_delete", "delete", "delete_file", ToolKind::Delete),
        ("call_move", "move", "move_file", ToolKind::Move),
        ("call_search", "search", "grep", ToolKind::Search),
        ("call_execute", "execute", "shell", ToolKind::Execute),
        ("call_think", "think", "thinking", ToolKind::Think),
        ("call_fetch", "fetch", "fetch", ToolKind::Fetch),
        ("call_switch", "switch_mode", "switch_mode", ToolKind::SwitchMode),
        ("call_other", "other", "custom", ToolKind::Other),
    ];
    let statuses = [
        ("call_pending", "pending", ToolStatus::Pending),
        ("call_running", "in_progress", ToolStatus::Running),
        ("call_completed", "completed", ToolStatus::Completed),
        ("call_failed", "failed", ToolStatus::Error),
    ];
    let mut updates = Vec::new();
    for &(id, kind, name, _) in &kinds {
        let extra = match kind {
            "read" => json!({ "rawInput": { "path": "/work/read.rs" } }),
            "edit" => json!({
                "content": [{
                    "type": "diff",
                    "path": "/work/edit.rs",
                    "oldText": "old",
                    "newText": "new",
                }],
            }),
            "search" => json!({ "rawInput": { "query": "needle" } }),
            "execute" => json!({ "rawInput": { "command": "cargo test", "cwd": "/work" } }),
            _ => json!({}),
        };
        updates.push(tool_update(id, kind, "completed", name, extra));
    }
    for (id, status, _) in &statuses {
        updates.push(tool_update(id, "other", status, "custom", json!({})));
    }
    let (_fake, transcript) = run_updates(&updates).await;
    for &(id, _kind, name, expected_kind) in &kinds {
        let call = tool_call(&transcript, id);
        assert_eq!(call.kind, expected_kind, "{id}");
        assert_eq!(
            call.title.as_deref(),
            Some(format!("Title for {id}").as_str()),
            "{id}"
        );
        assert_eq!(call.identity.name, name, "{id}");
        assert_eq!(call.status, ToolStatus::Completed, "{id}");
        assert_eq!(call.locations.len(), 1, "{id}");
        assert_eq!(call.locations[0].path, format!("/work/{id}.rs"));
        assert_eq!(call.locations[0].line, Some(7));
    }
    let read = tool_call(&transcript, "call_read");
    assert!(matches!(
        &read.detail,
        ToolDetail::Read { path: Some(path), directory: false, image: false, .. }
            if path == "/work/call_read.rs"
    ));
    let edit = tool_call(&transcript, "call_edit");
    let ToolDetail::FileEdits(edits) = &edit.detail else {
        panic!("edit diff maps to FileEdits: {:?}", edit.detail);
    };
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].path, "/work/edit.rs");
    assert_eq!(edits[0].action, FileAction::Update);
    let delete = tool_call(&transcript, "call_delete");
    assert!(matches!(
        &delete.detail,
        ToolDetail::FileEdits(edits) if edits.len() == 1 && edits[0].action == FileAction::Delete
    ));
    let moved = tool_call(&transcript, "call_move");
    assert!(matches!(
        &moved.detail,
        ToolDetail::FileEdits(edits) if edits.len() == 1 && edits[0].action == FileAction::Rename
    ));
    let search = tool_call(&transcript, "call_search");
    assert!(matches!(
        &search.detail,
        ToolDetail::Search { query: Some(query), .. } if query == "needle"
    ));
    let execute = tool_call(&transcript, "call_execute");
    assert!(matches!(
        &execute.detail,
        ToolDetail::Command { command, cwd: Some(cwd), .. }
            if command == "cargo test" && cwd == "/work"
    ));
    assert_eq!(tool_call(&transcript, "call_fetch").detail, ToolDetail::None);
    assert_eq!(tool_call(&transcript, "call_think").detail, ToolDetail::Opaque);
    assert_eq!(tool_call(&transcript, "call_switch").detail, ToolDetail::Opaque);
    assert_eq!(tool_call(&transcript, "call_other").detail, ToolDetail::Opaque);
    for (id, _status, expected_status) in &statuses {
        assert_eq!(&tool_call(&transcript, id).status, expected_status, "{id}");
    }
    assert!(tool_call(&transcript, "call_failed").status.is_failure());
}

#[tokio::test]
async fn tool_call_update_patches_only_present_fields_and_replaces_content() {
    let updates = vec![
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_patch",
            "title": "Original title",
            "name": "edit_file",
            "kind": "edit",
            "status": "pending",
            "locations": [{ "path": "/work/a.rs", "line": 1 }],
            "rawInput": { "path": "/work/a.rs", "step": 1 },
            "content": [{ "type": "content", "content": { "type": "text", "text": "old content" } }],
        }),
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call_patch",
            "status": "in_progress",
        }),
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call_patch",
            "status": "completed",
            "content": [{ "type": "content", "content": { "type": "text", "text": "new content" } }],
            "rawOutput": "done",
        }),
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call_patch",
            "title": "Updated title",
            "name": "read_file",
            "kind": "read",
            "locations": [],
            "rawInput": { "path": "/work/b.rs", "step": 2 },
        }),
    ];
    let (_fake, transcript) = run_updates(&updates).await;
    let call = tool_call(&transcript, "call_patch");
    assert_eq!(call.kind, ToolKind::Read);
    assert_eq!(call.title.as_deref(), Some("Updated title"));
    assert_eq!(call.identity.name, "read_file");
    assert_eq!(call.status, ToolStatus::Completed);
    assert!(
        call.locations.is_empty(),
        "empty locations replace the collection"
    );
    assert_eq!(call.input, Some(json!({ "path": "/work/b.rs", "step": 2 })));
    assert_eq!(call.output.raw, Some(json!("done")));
    assert_eq!(call.output.blocks, vec![ContentBlock::Text("new content".into())]);
    assert!(matches!(
        &call.detail,
        ToolDetail::Read { path: Some(path), .. } if path == "/work/b.rs"
    ));
}

#[tokio::test]
async fn tool_call_update_absent_fields_leave_the_previous_call_unchanged() {
    let updates = vec![
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_keep",
            "title": "Keep title",
            "name": "keep_name",
            "kind": "search",
            "status": "in_progress",
            "locations": [{ "path": "/work/keep.rs", "line": 3 }],
            "content": [{ "type": "content", "content": { "type": "text", "text": "kept" } }],
        }),
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call_keep",
            "rawOutput": { "text": "raw" },
        }),
    ];
    let (_fake, transcript) = run_updates(&updates).await;
    let call = tool_call(&transcript, "call_keep");
    assert_eq!(call.kind, ToolKind::Search);
    assert_eq!(call.title.as_deref(), Some("Keep title"));
    assert_eq!(call.identity.name, "keep_name");
    assert_eq!(call.status, ToolStatus::Running);
    assert_eq!(call.locations[0].path, "/work/keep.rs");
    assert_eq!(call.output.raw, Some(json!({ "text": "raw" })));
    assert_eq!(call.output.blocks, vec![ContentBlock::Text("kept".into())]);
}

#[tokio::test]
async fn tool_call_content_maps_text_diff_terminal_session_reference_and_failure() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    #[cfg(windows)]
    let terminal_command = json!({
        "sessionId": "{{sessionId}}",
        "command": "cmd",
        "args": ["/C", "echo terminal-marker"],
        "cwd": project_text,
    });
    #[cfg(unix)]
    let terminal_command = json!({
        "sessionId": "{{sessionId}}",
        "command": "sh",
        "args": ["-c", "printf 'terminal-marker\\n'"],
        "cwd": project_text,
    });
    let mut args = Vec::new();
    for (method, params) in [
        ("terminal/create", terminal_command),
        (
            "terminal/wait_for_exit",
            json!({ "sessionId": "{{sessionId}}", "terminalId": "{{last.terminalId}}" }),
        ),
    ] {
        args.push("--client-request".to_string());
        args.push(json!({ "method": method, "params": params }).to_string());
    }
    args.push("--defer-prompt-updates-until-client-requests".to_string());
    for update_value in [
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_text",
            "title": "Read listing",
            "kind": "read",
            "status": "completed",
            "rawInput": { "path": "/work/list.txt" },
            "content": [{ "type": "content", "content": { "type": "text", "text": "Found 3 configuration files" } }],
        }),
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_diff",
            "title": "Edit config",
            "kind": "edit",
            "status": "completed",
            "content": [{
                "type": "diff",
                "path": "/work/config.json",
                "oldText": "debug = false",
                "newText": "debug = true",
            }],
        }),
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_terminal",
            "title": "Run tests",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "cargo test" },
            "content": [{ "type": "terminal", "terminalId": "{{last.terminalId}}" }],
        }),
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_session",
            "title": "Join children",
            "kind": "other",
            "status": "completed",
            "content": [{ "type": "session", "sessionId": "ses_child_1" }],
        }),
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_failed",
            "title": "Failing command",
            "kind": "execute",
            "status": "failed",
            "rawInput": { "command": "false" },
            "rawOutput": { "error": "exit status 1" },
            "content": [{ "type": "content", "content": { "type": "text", "text": "command output" } }],
        }),
    ] {
        args.push("--prompt-update".to_string());
        args.push(update(update_value));
    }
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session_id = create_session(&client, &project_text).await;
    prompt(&client, &session_id, "msg_anchor").await;
    wait_idle(&client, &session_id).await;
    let transcript = client.transcript(&session_id).await.expect("transcript");

    assert_eq!(
        tool_call(&transcript, "call_text").output.blocks,
        vec![ContentBlock::Text("Found 3 configuration files".into())]
    );
    let diff = tool_call(&transcript, "call_diff");
    let ToolDetail::FileEdits(edits) = &diff.detail else {
        panic!("diff content maps to FileEdits: {:?}", diff.detail);
    };
    assert_eq!(edits[0].path, "/work/config.json");
    let hunk = edits[0].diff.as_deref().unwrap_or_default();
    assert!(hunk.contains("-debug = false"), "{hunk}");
    assert!(hunk.contains("+debug = true"), "{hunk}");
    let terminal = tool_call(&transcript, "call_terminal");
    assert!(
        terminal.output.blocks.iter().any(|block| matches!(
            block,
            ContentBlock::Terminal { output, truncated: false, .. }
                if output.contains("terminal-marker")
        )),
        "terminal output comes from the host terminal service: {:?}",
        terminal.output.blocks
    );
    let session_ref = tool_call(&transcript, "call_session");
    assert!(
        session_ref
            .output
            .blocks
            .iter()
            .any(|block| matches!(block, ContentBlock::SessionReference(id) if id == "ses_child_1"))
    );
    let failed = tool_call(&transcript, "call_failed");
    assert_eq!(failed.status, ToolStatus::Error);
    assert_eq!(failed.output.error.as_deref(), Some("exit status 1"));
    assert_eq!(
        failed.output.blocks,
        vec![ContentBlock::Text("command output".into())]
    );
    assert_eq!(
        fake.client_responses()
            .iter()
            .filter(|response| response.get("result").is_some())
            .count(),
        2,
        "terminal create and wait were answered"
    );
    client.detach(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn classic_plan_entries_map_to_the_turn_todo_list() {
    let updates = vec![json!({
        "sessionUpdate": "plan",
        "entries": [
            { "content": "Inspect parser", "priority": "high", "status": "completed" },
            { "content": "Patch decoder", "priority": "medium", "status": "in_progress" },
            { "content": "Run tests", "priority": "low", "status": "pending" },
        ],
    })];
    let (_fake, transcript) = run_updates(&updates).await;
    let anchor = transcript
        .anchor_of_user("msg_anchor")
        .expect("the user message anchors the turn");
    let turn = transcript.turn_for_user(&anchor);
    let todo = turn.todo.expect("the turn carries the todo list");
    assert_eq!(todo.steps.len(), 3);
    assert_eq!(todo.steps[0].text, "Inspect parser");
    assert_eq!(todo.steps[0].status, crate::backend::TodoStatus::Completed);
    assert_eq!(todo.steps[1].status, crate::backend::TodoStatus::InProgress);
    assert_eq!(todo.steps[2].status, crate::backend::TodoStatus::Pending);
}

#[tokio::test]
async fn plan_update_replaces_the_plan_with_the_same_id() {
    let updates = vec![
        json!({
            "sessionUpdate": "plan_update",
            "plan": {
                "type": "items",
                "planId": "plan-1",
                "entries": [{ "content": "First plan step", "priority": "high", "status": "pending" }],
            },
        }),
        json!({
            "sessionUpdate": "plan_update",
            "plan": {
                "type": "items",
                "planId": "plan-1",
                "entries": [{ "content": "Replacement step", "priority": "high", "status": "in_progress" }],
            },
        }),
    ];
    let (_fake, transcript) = run_updates(&updates).await;
    let anchor = transcript.anchor_of_user("msg_anchor").expect("anchor");
    let todo = transcript.turn_for_user(&anchor).todo.expect("todo list");
    assert_eq!(todo.steps.len(), 1);
    assert_eq!(todo.steps[0].text, "Replacement step");
    assert_eq!(todo.steps[0].status, crate::backend::TodoStatus::InProgress);
}

#[tokio::test]
async fn plan_removed_of_a_non_visible_plan_keeps_the_visible_plan() {
    let updates = vec![
        json!({
            "sessionUpdate": "plan_update",
            "plan": {
                "type": "items",
                "planId": "plan-1",
                "entries": [{ "content": "First plan", "priority": "high", "status": "pending" }],
            },
        }),
        json!({
            "sessionUpdate": "plan_update",
            "plan": {
                "type": "items",
                "planId": "plan-2",
                "entries": [{ "content": "Visible plan", "priority": "high", "status": "pending" }],
            },
        }),
        json!({ "sessionUpdate": "plan_removed", "planId": "plan-1" }),
    ];
    let (_fake, transcript) = run_updates(&updates).await;
    let anchor = transcript.anchor_of_user("msg_anchor").expect("anchor");
    let todo = transcript.turn_for_user(&anchor).todo.expect("todo list");
    assert_eq!(todo.steps.len(), 1);
    assert_eq!(todo.steps[0].text, "Visible plan");
}

#[tokio::test]
async fn plan_removed_of_the_visible_plan_clears_the_surface() {
    let updates = vec![
        json!({
            "sessionUpdate": "plan_update",
            "plan": {
                "type": "items",
                "planId": "plan-1",
                "entries": [{ "content": "Older plan", "priority": "high", "status": "pending" }],
            },
        }),
        json!({
            "sessionUpdate": "plan_update",
            "plan": {
                "type": "items",
                "planId": "plan-2",
                "entries": [{ "content": "Visible plan", "priority": "high", "status": "pending" }],
            },
        }),
        json!({ "sessionUpdate": "plan_removed", "planId": "plan-2" }),
    ];
    let (_fake, transcript) = run_updates(&updates).await;
    let anchor = transcript.anchor_of_user("msg_anchor").expect("anchor");
    let todo = transcript
        .turn_for_user(&anchor)
        .todo
        .expect("empty todo clears the surface");
    assert!(
        todo.steps.is_empty(),
        "removing the visible plan clears the surface instead of restoring an older plan"
    );
}

#[tokio::test]
async fn plan_removed_of_an_unknown_plan_is_ignored() {
    let updates = vec![
        json!({
            "sessionUpdate": "plan_update",
            "plan": {
                "type": "items",
                "planId": "plan-1",
                "entries": [{ "content": "Kept step", "priority": "high", "status": "pending" }],
            },
        }),
        json!({ "sessionUpdate": "plan_removed", "planId": "unknown-plan" }),
    ];
    let (_fake, transcript) = run_updates(&updates).await;
    let anchor = transcript.anchor_of_user("msg_anchor").expect("anchor");
    let todo = transcript.turn_for_user(&anchor).todo.expect("todo list");
    assert_eq!(todo.steps[0].text, "Kept step");
}

#[tokio::test]
async fn kind_change_from_location_only_edit_to_read_does_not_leak_fake_diff() {
    let updates = vec![
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_edit_to_read",
            "title": "Edit then read",
            "kind": "edit",
            "status": "in_progress",
            "locations": [{ "path": "/work/item.rs", "line": 1 }],
        }),
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call_edit_to_read",
            "kind": "read",
        }),
    ];
    let (_fake, transcript) = run_updates(&updates).await;
    let call = tool_call(&transcript, "call_edit_to_read");
    assert!(matches!(
        &call.detail,
        ToolDetail::Read { path: Some(path), .. } if path == "/work/item.rs"
    ));
    assert!(
        call.output.blocks.is_empty(),
        "a location-only edit must not become diff content on a read panel: {:?}",
        call.output.blocks
    );
    let card = CardBuilder::new()
        .with_state(CardState::Streaming)
        .with_tool(ToolPanel::new(call.clone()))
        .build();
    let text = crate::bridge::test_support::card_text(&card);
    assert!(text.contains("/work/item.rs"), "{text}");
    assert!(!text.contains("@@"), "no fake diff on the read panel: {text}");
}

#[tokio::test]
async fn markdown_plan_update_keeps_prose_with_checklist_steps() {
    let updates = vec![json!({
        "sessionUpdate": "plan_update",
        "plan": {
            "type": "markdown",
            "planId": "plan-prose",
            "content": "Keep the deployment safe.\n- [ ] Update config",
        },
    })];
    let (_fake, transcript) = run_updates(&updates).await;
    let anchor = transcript.anchor_of_user("msg_anchor").expect("anchor");
    let todo = transcript.turn_for_user(&anchor).todo.expect("todo list");
    assert_eq!(todo.steps.len(), 1);
    assert_eq!(todo.steps[0].text, "Update config");
    assert_eq!(
        todo.explanation.as_deref(),
        Some("Keep the deployment safe."),
        "the prose beside checklist items stays on the plan surface"
    );
}

#[tokio::test]
async fn markdown_plan_update_maps_checklist_steps() {
    let updates = vec![json!({
        "sessionUpdate": "plan_update",
        "plan": {
            "type": "markdown",
            "planId": "plan-md",
            "content": "## Steps\n- [ ] Inspect parser\n- [x] Patch decoder",
        },
    })];
    let (_fake, transcript) = run_updates(&updates).await;
    let anchor = transcript.anchor_of_user("msg_anchor").expect("anchor");
    let todo = transcript.turn_for_user(&anchor).todo.expect("todo list");
    assert_eq!(todo.steps.len(), 2);
    assert_eq!(todo.steps[0].text, "Inspect parser");
    assert_eq!(todo.steps[0].status, crate::backend::TodoStatus::Pending);
    assert_eq!(todo.steps[1].text, "Patch decoder");
    assert_eq!(todo.steps[1].status, crate::backend::TodoStatus::Completed);
}

#[tokio::test]
async fn compaction_updates_and_summary_chunks_patch_the_neutral_entry() {
    let updates = vec![
        json!({
            "sessionUpdate": "compaction_update",
            "compactionId": "cmp-done",
            "status": "in_progress",
        }),
        json!({
            "sessionUpdate": "compaction_summary_chunk",
            "compactionId": "cmp-done",
            "content": { "type": "text", "text": "partial " },
        }),
        json!({
            "sessionUpdate": "compaction_update",
            "compactionId": "cmp-done",
            "status": "completed",
            "summary": [{ "type": "text", "text": "final summary" }],
        }),
        json!({
            "sessionUpdate": "compaction_summary_chunk",
            "compactionId": "cmp-chunks",
            "content": { "type": "text", "text": "first " },
        }),
        json!({
            "sessionUpdate": "compaction_summary_chunk",
            "compactionId": "cmp-chunks",
            "content": { "type": "text", "text": "second" },
        }),
        json!({
            "sessionUpdate": "compaction_update",
            "compactionId": "cmp-chunks",
            "status": "completed",
        }),
        json!({
            "sessionUpdate": "compaction_update",
            "compactionId": "cmp-failed",
            "status": "failed",
            "error": "context overflow",
        }),
        json!({
            "sessionUpdate": "compaction_update",
            "compactionId": "cmp-kept",
            "status": "in_progress",
            "summary": [{ "type": "text", "text": "kept summary" }],
        }),
        json!({
            "sessionUpdate": "compaction_update",
            "compactionId": "cmp-kept",
            "status": "completed",
        }),
    ];
    let (_fake, transcript) = run_updates(&updates).await;
    let compactions: Vec<_> = transcript
        .messages
        .iter()
        .filter(|message| message.role == MessageRole::Other("compaction".into()))
        .filter_map(|message| match message.parts.first() {
            Some(Part::Compaction(fact)) => Some(fact.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        compactions.len(),
        4,
        "each compaction id is one entry, not one per update"
    );
    assert_eq!(compactions[0].status, CompactionStatus::Completed);
    assert_eq!(compactions[0].reason, CompactionReason::Auto);
    assert_eq!(compactions[0].summary, "final summary");
    assert_eq!(compactions[0].error, None);
    assert_eq!(compactions[1].status, CompactionStatus::Completed);
    assert_eq!(compactions[1].summary, "first second");
    assert_eq!(compactions[2].status, CompactionStatus::Failed);
    assert_eq!(compactions[2].error.as_deref(), Some("context overflow"));
    assert_eq!(compactions[3].status, CompactionStatus::Completed);
    assert_eq!(compactions[3].summary, "kept summary");
}

#[tokio::test]
async fn edit_diff_with_empty_new_text_stays_an_edit() {
    let updates = vec![json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "call_empty_edit",
        "title": "Clear file",
        "kind": "edit",
        "status": "completed",
        "content": [{
            "type": "diff",
            "path": "/work/emptied.txt",
            "oldText": "old",
            "newText": "",
        }],
    })];
    let (_fake, transcript) = run_updates(&updates).await;
    let call = tool_call(&transcript, "call_empty_edit");
    let ToolDetail::FileEdits(edits) = &call.detail else {
        panic!("edit diff maps to FileEdits: {:?}", call.detail);
    };
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].path, "/work/emptied.txt");
    assert_eq!(
        edits[0].action,
        FileAction::Update,
        "an edit emptied by the agent is still an edit, not a deletion"
    );
    let card = CardBuilder::new()
        .with_state(CardState::Done)
        .with_tool(ToolPanel::new(call.clone()))
        .build();
    let text = crate::bridge::test_support::card_text(&card);
    assert!(text.contains("编辑"), "{text}");
    assert!(!text.contains("删除"), "{text}");
}

#[tokio::test]
async fn assistant_chunks_after_compaction_keep_transcript_order() {
    let updates = vec![
        json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "before" },
        }),
        json!({
            "sessionUpdate": "compaction_update",
            "compactionId": "cmp-order",
            "status": "completed",
            "summary": [{ "type": "text", "text": "middle" }],
        }),
        json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "after" },
        }),
    ];
    let (_fake, transcript) = run_updates(&updates).await;
    let before = transcript
        .messages
        .iter()
        .position(|message| message.role == MessageRole::Assistant && message.text() == "before")
        .expect("assistant chunk before compaction");
    let compaction = transcript
        .messages
        .iter()
        .position(|message| message.role == MessageRole::Other("compaction".into()))
        .expect("compaction message");
    let after = transcript
        .messages
        .iter()
        .position(|message| message.role == MessageRole::Assistant && message.text() == "after")
        .expect("assistant chunk after compaction");
    assert!(
        before < compaction && compaction < after,
        "compaction row sits between the assistant chunks in transcript order: {before}, {compaction}, {after}"
    );
}

#[tokio::test]
async fn empty_compaction_summary_chunk_creates_no_entry() {
    let updates = vec![json!({
        "sessionUpdate": "compaction_summary_chunk",
        "compactionId": "cmp-empty-chunk",
        "content": { "type": "text", "text": "" },
    })];
    let (_fake, transcript) = run_updates(&updates).await;
    let count = transcript
        .messages
        .iter()
        .filter(|message| message.role == MessageRole::Other("compaction".into()))
        .count();
    assert_eq!(count, 0, "an empty summary chunk must not create a Running row");
}

#[tokio::test]
async fn same_kind_edit_locations_update_refreshes_the_file_detail() {
    let updates = vec![
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_edit_locations",
            "title": "Edit file",
            "kind": "edit",
            "status": "in_progress",
            "locations": [{ "path": "/old", "line": 1 }],
        }),
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call_edit_locations",
            "locations": [{ "path": "/new", "line": 2 }],
        }),
    ];
    let (_fake, transcript) = run_updates(&updates).await;
    let call = tool_call(&transcript, "call_edit_locations");
    assert_eq!(call.locations[0].path, "/new");
    let ToolDetail::FileEdits(edits) = &call.detail else {
        panic!("the same-kind edit keeps FileEdits detail: {:?}", call.detail);
    };
    assert_eq!(edits.len(), 1);
    assert_eq!(
        edits[0].path, "/new",
        "locations update refreshes synthesized edit detail"
    );
    assert_eq!(call.status, ToolStatus::Running);
    let card = CardBuilder::new()
        .with_state(CardState::Streaming)
        .with_tool(ToolPanel::new(call.clone()))
        .build();
    let text = crate::bridge::test_support::card_text(&card);
    assert!(text.contains("/new"), "{text}");
    assert!(!text.contains("/old"), "{text}");
}

#[tokio::test]
async fn opaque_tool_title_update_refreshes_identity_without_name() {
    let updates = vec![
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_title",
            "title": "Join children",
            "kind": "other",
            "status": "in_progress",
        }),
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call_title",
            "title": "Join failed",
        }),
    ];
    let (_fake, transcript) = run_updates(&updates).await;
    let call = tool_call(&transcript, "call_title");
    assert_eq!(call.title.as_deref(), Some("Join failed"));
    assert_eq!(call.identity.name, "Join failed");
    assert_eq!(call.status, ToolStatus::Running);
    let card = CardBuilder::new()
        .with_state(CardState::Streaming)
        .with_tool(ToolPanel::new(call.clone()))
        .build();
    let text = crate::bridge::test_support::card_text(&card);
    assert!(text.contains("Join failed"), "{text}");
    assert!(!text.contains("Join children"), "{text}");
}

#[tokio::test]
async fn mixed_diff_and_text_content_renders_both() {
    let updates = vec![json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "call_mixed",
        "title": "Edit with note",
        "kind": "edit",
        "status": "completed",
        "content": [
            {
                "type": "diff",
                "path": "/work/a.rs",
                "oldText": "old",
                "newText": "new",
            },
            { "type": "content", "content": { "type": "text", "text": "after note" } },
        ],
    })];
    let (_fake, transcript) = run_updates(&updates).await;
    let call = tool_call(&transcript, "call_mixed");
    assert_eq!(call.detail, ToolDetail::Opaque);
    let texts: Vec<&str> = call
        .output
        .blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(texts.contains(&"after note"), "{texts:?}");
    let diff = texts
        .iter()
        .find(|text| text.contains("@@"))
        .copied()
        .expect("diff text");
    assert!(diff.contains("--- /work/a.rs"), "{diff}");
    assert!(diff.contains("+++ /work/a.rs"), "{diff}");
    assert!(diff.contains("-old"), "{diff}");
    assert!(diff.contains("+new"), "{diff}");
}

#[tokio::test]
async fn malformed_compaction_updates_create_no_entry() {
    let updates = vec![
        json!({
            "sessionUpdate": "compaction_update",
            "compactionId": "cmp-noop",
        }),
        json!({
            "sessionUpdate": "compaction_update",
            "compactionId": "cmp-number",
            "status": 42,
        }),
        json!({
            "sessionUpdate": "compaction_update",
            "compactionId": "cmp-empty",
            "status": "",
        }),
    ];
    let (_fake, transcript) = run_updates(&updates).await;
    let count = transcript
        .messages
        .iter()
        .filter(|message| message.role == MessageRole::Other("compaction".into()))
        .count();
    assert_eq!(count, 0, "malformed updates must not create a phantom compaction");
}

#[tokio::test]
async fn unknown_and_cancelled_compaction_statuses_are_preserved_without_error() {
    let updates = vec![
        json!({
            "sessionUpdate": "compaction_update",
            "compactionId": "cmp-cancelled",
            "status": "cancelled",
        }),
        json!({
            "sessionUpdate": "compaction_update",
            "compactionId": "cmp-future",
            "status": "_future_status",
        }),
    ];
    let (_fake, transcript) = run_updates(&updates).await;
    let compactions: Vec<_> = transcript
        .messages
        .iter()
        .filter(|message| message.role == MessageRole::Other("compaction".into()))
        .filter_map(|message| match message.parts.first() {
            Some(Part::Compaction(fact)) => Some(fact.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(compactions.len(), 2);
    assert_eq!(compactions[0].status, CompactionStatus::Other("cancelled".into()));
    assert_eq!(compactions[0].error, None, "no invented cancelled error");
    assert_eq!(
        compactions[1].status,
        CompactionStatus::Other("_future_status".into())
    );
    assert_eq!(compactions[1].error, None);
}

fn started_store() -> (AcpSessionStore, String) {
    let store = AcpSessionStore::new();
    let id = store
        .insert("wire".into(), "/work".into(), 1, 1_000)
        .expect("insert session");
    store
        .begin_prompt(&id, 1, "msg_anchor", "do the work")
        .expect("begin prompt");
    (store, id)
}

fn updated_ms(store: &AcpSessionStore, id: &str) -> i64 {
    store
        .session_info(id)
        .and_then(|info| info.time)
        .map(|time| time.updated)
        .expect("session time")
}

fn apply_store_update(store: &AcpSessionStore, update: Value) {
    store.apply_update(1, &json!({ "sessionId": "wire", "update": update }));
}

#[test]
fn tool_updates_advance_session_updated_time() {
    let (store, id) = started_store();
    let before = updated_ms(&store, &id);
    apply_store_update(
        &store,
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_time",
            "title": "Timed tool",
            "kind": "other",
            "status": "in_progress",
        }),
    );
    let created = updated_ms(&store, &id);
    assert!(created > before, "tool_call advances updated time");
    apply_store_update(
        &store,
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call_time",
            "status": "completed",
        }),
    );
    assert!(
        updated_ms(&store, &id) > created,
        "tool_call_update advances updated time"
    );
}

#[test]
fn plan_updates_advance_session_updated_time() {
    let (store, id) = started_store();
    let before = updated_ms(&store, &id);
    apply_store_update(
        &store,
        json!({
            "sessionUpdate": "plan_update",
            "plan": {
                "type": "items",
                "planId": "plan-time",
                "entries": [{ "content": "Step", "priority": "high", "status": "pending" }],
            },
        }),
    );
    let applied = updated_ms(&store, &id);
    assert!(applied > before, "plan_update advances updated time");
    apply_store_update(
        &store,
        json!({ "sessionUpdate": "plan_removed", "planId": "plan-time" }),
    );
    assert!(
        updated_ms(&store, &id) > applied,
        "plan_removed advances updated time"
    );
}

#[test]
fn compaction_updates_advance_session_updated_time() {
    let (store, id) = started_store();
    let before = updated_ms(&store, &id);
    apply_store_update(
        &store,
        json!({
            "sessionUpdate": "compaction_update",
            "compactionId": "cmp-time",
            "status": "in_progress",
        }),
    );
    let created = updated_ms(&store, &id);
    assert!(created > before, "compaction_update advances updated time");
    apply_store_update(
        &store,
        json!({
            "sessionUpdate": "compaction_summary_chunk",
            "compactionId": "cmp-time",
            "content": { "type": "text", "text": "chunk" },
        }),
    );
    let chunked = updated_ms(&store, &id);
    assert!(
        chunked > created,
        "compaction_summary_chunk advances updated time"
    );
    apply_store_update(
        &store,
        json!({
            "sessionUpdate": "compaction_update",
            "compactionId": "cmp-time",
            "status": "completed",
        }),
    );
    assert!(
        updated_ms(&store, &id) > chunked,
        "a compaction patch advances updated time"
    );
}

#[test]
fn tool_output_text_includes_terminal_and_session_reference_blocks() {
    let output = ToolOutput {
        raw: None,
        blocks: vec![
            ContentBlock::Terminal {
                terminal_id: "term_1".into(),
                output: "terminal output".into(),
                truncated: false,
            },
            ContentBlock::SessionReference("ses_child_1".into()),
        ],
        error: None,
    };
    assert_eq!(output.text().as_deref(), Some("terminal outputses_child_1"));
}

#[test]
fn decoded_tool_calls_render_each_kind_and_status_on_the_tool_panel() {
    let kinds = [
        (
            "read",
            "read",
            "read_tool",
            json!({ "rawInput": { "path": "/work/a.rs" } }),
        ),
        (
            "edit",
            "edit",
            "edit_tool",
            json!({
                "content": [{
                    "type": "diff",
                    "path": "/work/a.rs",
                    "oldText": "old",
                    "newText": "new",
                }],
            }),
        ),
        ("delete", "delete", "delete_tool", json!({})),
        ("move", "move", "move_tool", json!({})),
        (
            "search",
            "search",
            "grep",
            json!({ "rawInput": { "query": "needle" } }),
        ),
        (
            "execute",
            "execute",
            "shell",
            json!({ "rawInput": { "command": "cargo test" } }),
        ),
        ("think", "think", "thinking", json!({})),
        ("fetch", "fetch", "fetch", json!({})),
        ("switch_mode", "switch_mode", "switch_mode", json!({})),
        ("other", "other", "custom", json!({})),
    ];
    let tokens = [
        "read",
        "edit",
        "edit",
        "edit",
        "grep",
        "shell",
        "thinking",
        "fetch",
        "switch_mode",
        "custom",
    ];
    for ((kind, _wire_kind, name, extra), token) in kinds.into_iter().zip(tokens) {
        let mut value = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": format!("call_{kind}"),
            "title": format!("Tool {kind}"),
            "name": name,
            "kind": kind,
            "status": "completed",
            "locations": [{ "path": "/work/a.rs", "line": 1 }],
        });
        if let Value::Object(extra) = extra {
            value.as_object_mut().expect("object").extend(extra);
        }
        let call = crate::acp::tool::decode_tool_call(&value, 1).expect("decoded tool call");
        let card = CardBuilder::new()
            .with_state(CardState::Done)
            .with_tool(ToolPanel::new(call))
            .build();
        let text = crate::bridge::test_support::card_text(&card);
        assert!(
            text.contains(&format!("✅ {token}")),
            "{kind} renders through its neutral token `{token}`: {text}"
        );
    }

    let statuses = [
        ("pending", "⏳"),
        ("in_progress", "⏳"),
        ("completed", "✅"),
        ("failed", "❌"),
    ];
    for (wire, icon) in statuses {
        let call = crate::acp::tool::decode_tool_call(
            &json!({
                "sessionUpdate": "tool_call",
                "toolCallId": format!("call_{wire}"),
                "title": "Status tool",
                "name": "tool",
                "kind": "other",
                "status": wire,
                "rawOutput": { "error": "boom" },
            }),
            1,
        )
        .expect("decoded tool call");
        let card = CardBuilder::new()
            .with_state(CardState::Streaming)
            .with_tool(ToolPanel::new(call))
            .build();
        let text = crate::bridge::test_support::card_text(&card);
        assert!(
            text.contains(&format!("{icon} tool")),
            "status `{wire}` renders icon {icon}: {text}"
        );
        if wire == "failed" {
            assert!(text.contains("❌ boom"), "the failure message renders: {text}");
        }
    }
}
