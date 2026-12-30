//! The identity → view contract (#1135): one tool renders through both the
//! Tool Panel and the permission card from the same [`ToolFamily`].

use crate::backend::types::PermissionRequest;
use crate::backend::{
    DelegationEffect, FileAction, FileEdit, SearchScope, ToolCall, ToolDetail, ToolIdentity, ToolKind,
    ToolOutput, ToolStatus,
};
use crate::bridge::request::kind::describe_permission;
use crate::feishu::card::CardState;
use crate::feishu::card::shell::CardBuilder;
use crate::feishu::card::tool_render::ToolPanel;

use super::{ToolFamily, ToolView, permission_view};

fn panel(kind: ToolKind, detail: ToolDetail) -> ToolPanel {
    ToolPanel::new(ToolCall {
        identity: ToolIdentity {
            name: "probe".to_string(),
            call_id: "call_probe".to_string(),
        },
        kind,
        detail,
        status: ToolStatus::Completed,
        output: ToolOutput::default(),
        ..ToolCall::default()
    })
}

/// One permission request as an adapter reports it: the action name, one
/// pattern, and the metadata the renderer reads.
fn permission(action: &str, metadata: serde_json::Value) -> PermissionRequest {
    PermissionRequest {
        request_id: "per_1".to_string(),
        session_id: Some("ses_1".to_string()),
        permission: Some(action.to_string()),
        patterns: vec!["/proj/src/main.rs".to_string()],
        metadata: Some(metadata),
        always: vec![],
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }
}

fn panel_markdown(panel: ToolPanel) -> serde_json::Value {
    let card = CardBuilder::new()
        .with_state(CardState::Done)
        .with_tool(panel)
        .build();
    card["body"]["elements"][0]["elements"][0]["content"].clone()
}

/// One identity per pair: the permission action name the adapters report and a
/// call of the same tool, rendered through the panel. The two surfaces must
/// classify to the SAME family — the whole point of one owner — and each must
/// actually render (the panel a body, the permission its icon and sentence).
#[test]
fn one_tool_renders_through_both_surfaces() {
    let cases: Vec<(&str, ToolPanel)> = vec![
        (
            "shell",
            panel(
                ToolKind::Execute,
                ToolDetail::Command {
                    command: "make test".to_string(),
                    cwd: None,
                    description: None,
                    exit: Some(0),
                    timeout: false,
                },
            ),
        ),
        (
            "edit",
            panel(
                ToolKind::Edit,
                ToolDetail::FileEdits(vec![FileEdit {
                    path: "/x/a.rs".to_string(),
                    action: FileAction::Update,
                    rename_to: None,
                    diff: Some("@@ -1 +1 @@\n-old\n+new".to_string()),
                }]),
            ),
        ),
        (
            "read",
            panel(
                ToolKind::Read,
                ToolDetail::Read {
                    path: Some("/x/a.rs".to_string()),
                    preview: None,
                    directory: false,
                    image: false,
                },
            ),
        ),
        (
            "websearch",
            panel(
                ToolKind::Search,
                ToolDetail::Search {
                    query: Some("rust".to_string()),
                    matches: None,
                    scope: SearchScope::Web,
                },
            ),
        ),
        (
            "glob",
            panel(
                ToolKind::Search,
                ToolDetail::Search {
                    query: Some("**/*.rs".to_string()),
                    matches: None,
                    scope: SearchScope::FileName,
                },
            ),
        ),
        ("webfetch", panel(ToolKind::Fetch, ToolDetail::None)),
        (
            "task",
            panel(
                ToolKind::Other,
                ToolDetail::Delegation {
                    runs: Vec::new(),
                    effect: DelegationEffect::Launch,
                },
            ),
        ),
        ("skill", panel(ToolKind::Other, ToolDetail::Skill)),
        ("question", panel(ToolKind::Other, ToolDetail::Ask)),
    ];
    for (action, call) in cases {
        let family = ToolView::of(&call).family();
        assert_eq!(
            permission_view(action).family,
            Some(family),
            "{action}: both surfaces name one tool"
        );
        assert!(
            !panel_markdown(call).as_str().unwrap_or_default().is_empty(),
            "{action}: the panel renders a body"
        );
        // The permission surface's own renderer, not just its table: its body
        // names the same tool.
        let words = permission_view(action);
        let body = describe_permission(&permission(action, serde_json::json!({})));
        assert!(
            body.starts_with(&format!("{} **{}**", words.icon, words.label)),
            "{action}: the permission body renders its words: {body}"
        );
    }
}

/// The same identity, characterized end to end: a shell call's panel text and a
/// `shell` permission's body, both from this module's one classification.
#[test]
fn a_shell_call_and_a_shell_permission_render_from_one_identity() {
    let call = panel(
        ToolKind::Execute,
        ToolDetail::Command {
            command: "make test".to_string(),
            cwd: Some("/work".to_string()),
            description: None,
            exit: Some(0),
            timeout: false,
        },
    );
    let body = panel_markdown(call).as_str().unwrap_or_default().to_string();
    assert!(
        body.contains("`make test`") && body.contains("📁 `/work`"),
        "the panel renders the command and its directory: {body}"
    );
    let words = permission_view("shell");
    assert_eq!(
        (words.icon, words.label),
        ("⚡", "执行 Shell 命令"),
        "the permission surface names the same tool"
    );
    let body = describe_permission(&permission("shell", serde_json::json!({})));
    assert_eq!(
        body.lines().next(),
        Some("⚡ **执行 Shell 命令**"),
        "the permission card renders the same tool's sentence: {body}"
    );
}

/// Only an action whose request IS a diff (`edit`/`patch`/`apply_patch`) takes
/// the diff body; `write` shares the FileEdits panel family but keeps its
/// scaffolding. One table answers both the body and the file-led target.
#[test]
fn the_permission_diff_flag_is_per_action_not_per_family() {
    for action in ["edit", "patch", "apply_patch"] {
        let view = permission_view(action);
        assert_eq!(view.family, Some(ToolFamily::FileEdits), "{action}");
        assert!(view.renders_diff_body, "{action} renders its diff");
    }
    let write = permission_view("write");
    assert_eq!(write.family, Some(ToolFamily::FileEdits));
    assert!(!write.renders_diff_body, "write keeps its scaffolding");
}

/// An action the table does not know is the generic `🔐 执行操作` — never a
/// silently missing row nor another tool's words.
#[test]
fn an_unknown_action_renders_the_generic_words() {
    for action in ["mystery", "", "?"] {
        let view = permission_view(action);
        assert_eq!(
            (view.icon, view.label, view.family),
            ("🔐", "执行操作", None),
            "{action:?}"
        );
    }
}

/// The FileEdits identity end to end: the panel renders the hunks and the
/// permission body renders the same change, both selected by this module — the
/// panel by `(kind, detail)`, the permission by its action name and the one
/// `renders_diff_body` flag.
#[test]
fn a_file_edit_and_an_edit_permission_render_the_same_change() {
    let diff = "@@ -1 +1 @@\n-old\n+new";
    let call = panel(
        ToolKind::Edit,
        ToolDetail::FileEdits(vec![FileEdit {
            path: "/x/a.rs".to_string(),
            action: FileAction::Update,
            rename_to: None,
            diff: Some(diff.to_string()),
        }]),
    );
    assert_eq!(
        ToolView::of(&call).family(),
        permission_view("edit").family.expect("edit names the family"),
        "one tool"
    );
    let panel_body = panel_markdown(call).as_str().unwrap_or_default().to_string();
    assert!(
        panel_body.contains("+new"),
        "the panel renders the hunk: {panel_body}"
    );
    let permission_body = describe_permission(&permission(
        "edit",
        serde_json::json!({"filepath": "/x/a.rs", "diff": diff}),
    ));
    assert!(
        permission_body.contains("**改动**: 📄 `/x/a.rs` (+1 −1)") && permission_body.contains("+new"),
        "the permission card renders the same change: {permission_body}"
    );
}

/// A neutral tool-call context on a permission request selects the same view
/// family as the Tool Panel for that `(kind, detail)` and renders the call's
/// title, detail and locations through the shared classification.
#[test]
fn neutral_permission_context_renders_through_the_tool_call_view() {
    use super::permission_view_for_tool;
    use crate::backend::types::{PermissionRequest, PermissionToolContext};
    use crate::backend::{ToolDetail, ToolKind, ToolLocation};

    let cases: Vec<(ToolKind, ToolDetail, Vec<ToolLocation>, &str)> = vec![
        (
            ToolKind::Execute,
            ToolDetail::Command {
                command: "make test".to_string(),
                cwd: Some("/work".to_string()),
                description: None,
                exit: Some(0),
                timeout: false,
            },
            vec![ToolLocation {
                path: "/work/Makefile".to_string(),
                line: Some(1),
            }],
            "make test",
        ),
        (
            ToolKind::Read,
            ToolDetail::Read {
                path: Some("/work/src/lib.rs".to_string()),
                preview: None,
                directory: false,
                image: false,
            },
            vec![ToolLocation {
                path: "/work/src/lib.rs".to_string(),
                line: Some(8),
            }],
            "/work/src/lib.rs",
        ),
        (
            ToolKind::Edit,
            ToolDetail::FileEdits(vec![FileEdit {
                path: "/work/src/lib.rs".to_string(),
                action: FileAction::Update,
                rename_to: None,
                diff: Some("@@ -1 +1 @@\n-old\n+new".to_string()),
            }]),
            vec![ToolLocation {
                path: "/work/src/lib.rs".to_string(),
                line: Some(1),
            }],
            "+new",
        ),
        (
            ToolKind::Search,
            ToolDetail::Search {
                query: Some("rust".to_string()),
                matches: None,
                scope: SearchScope::Content,
            },
            vec![],
            "rust",
        ),
        (
            ToolKind::Fetch,
            ToolDetail::None,
            vec![ToolLocation {
                path: "https://example.com".to_string(),
                line: None,
            }],
            "https://example.com",
        ),
    ];
    for (kind, detail, locations, expected) in cases {
        let call = ToolCall {
            identity: ToolIdentity {
                name: "probe".to_string(),
                call_id: "call_probe".to_string(),
            },
            kind,
            detail: detail.clone(),
            title: Some("Agent title".to_string()),
            locations: locations.clone(),
            status: ToolStatus::Pending,
            output: ToolOutput::default(),
            ..ToolCall::default()
        };
        assert_eq!(
            permission_view_for_tool(kind, &detail).family,
            Some(ToolView::of(&ToolPanel::new(call)).family()),
            "the permission card and Tool Panel name one family"
        );
        let request = PermissionRequest {
            request_id: "per_ctx".to_string(),
            session_id: Some("ses_1".to_string()),
            permission: None,
            patterns: vec![],
            metadata: None,
            always: vec![],
            options: crate::backend::types::default_permission_options(true),
            decision: Default::default(),
            tool: Some(Box::new(PermissionToolContext {
                kind,
                detail,
                title: Some("Agent title".to_string()),
                locations,
                blocks: Vec::new(),
            })),
        };
        let body = describe_permission(&request);
        let view = permission_view_for_tool(kind, &request.tool.as_ref().expect("context").detail);
        assert!(
            body.starts_with(&format!("{} **{}**", view.icon, view.label)),
            "the context selects the shared label: {body}"
        );
        assert!(body.contains("Agent title"), "the title renders: {body}");
        assert!(body.contains(expected), "the detail value renders: {body}");
    }
}

/// Agent-supplied context fields are single-line sanitized and clipped per
/// field in the permission body, even without the card summary/companion.
#[test]
fn permission_context_fields_are_hygienic_and_per_field_clipped() {
    use crate::backend::types::{PermissionRequest, PermissionToolContext};
    use crate::backend::{ToolDetail, ToolKind, ToolLocation};

    let long_title = format!("line1\nline2 `tick` {}", "x".repeat(3_200));
    let request = PermissionRequest {
        request_id: "per_hygiene".to_string(),
        session_id: Some("ses_1".to_string()),
        permission: None,
        patterns: vec![],
        metadata: None,
        always: vec![],
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: Some(Box::new(PermissionToolContext {
            kind: ToolKind::Other,
            detail: ToolDetail::Opaque,
            title: Some(long_title),
            locations: vec![ToolLocation {
                path: "/work/a`b\nc.rs".to_string(),
                line: Some(2),
            }],
            blocks: Vec::new(),
        })),
    };
    let body = describe_permission(&request);
    assert!(body.contains("**标题**: `line1 line2 'tick' xxx"), "{body}");
    assert!(body.contains('…'), "the per-field value is clipped: {body}");
    assert!(body.contains("- `/work/a'b c.rs:2`"), "{body}");
    assert!(!body.contains("`tick`"), "{body}");
}

/// The permission view is derived from the same `ToolView::of` classification
/// as the Tool Panel, so edge pairs cannot diverge by arm precedence.
#[test]
fn permission_view_matches_tool_view_on_disagreeing_pairs() {
    use super::permission_view_for_tool;
    use crate::backend::{ToolDetail, ToolKind};

    let cases = vec![
        ((ToolKind::Edit, ToolDetail::Opaque), None, "🔐", "执行操作"),
        ((ToolKind::Delete, ToolDetail::Opaque), None, "🔐", "执行操作"),
        ((ToolKind::Move, ToolDetail::Opaque), None, "🔐", "执行操作"),
        (
            (ToolKind::Edit, ToolDetail::FileEdits(vec![])),
            None,
            "🔐",
            "执行操作",
        ),
        (
            (ToolKind::Read, ToolDetail::Plan),
            Some(ToolFamily::Plan),
            "📋",
            "更新计划",
        ),
        (
            (
                ToolKind::Edit,
                ToolDetail::Read {
                    path: None,
                    preview: None,
                    directory: false,
                    image: true,
                },
            ),
            Some(ToolFamily::ImageRead),
            "🖼️",
            "查看图片",
        ),
    ];
    for ((kind, detail), expected_family, expected_icon, expected_label) in cases {
        let view = permission_view_for_tool(kind, &detail);
        let tool_family = ToolView::of(&panel(kind, detail.clone())).family();
        let derived_family = (tool_family != ToolFamily::Vendor).then_some(tool_family);
        assert_eq!(
            view.family, derived_family,
            "({kind:?}, {detail:?}) must follow ToolView::of"
        );
        assert_eq!(view.family, expected_family, "({kind:?}, {detail:?})");
        assert_eq!((view.icon, view.label), (expected_icon, expected_label));
    }
}
