//! ACP tool call decoding into the neutral [`ToolCall`] facts (ADR-0105,
//! ADR-0147 decision 6): `tool_call` creates the call, `tool_call_update`
//! patches only the fields it carries and replaces `content` when present.

use serde_json::Value;

use crate::backend::{
    ContentBlock, FileAction, FileEdit, SearchScope, ToolCall, ToolDetail, ToolIdentity, ToolKind,
    ToolLocation, ToolOutput, ToolStatus, merge_file_edits,
};

/// One decoded `ToolCallContent` item before the detail choice decides whether
/// a diff is rendered through [`ToolDetail::FileEdits`] or as output text.
#[derive(Debug, Clone)]
enum DecodedItem {
    Block(ContentBlock),
    Diff(FileEdit),
}

/// Decode one `tool_call` update into a brand new neutral call.
pub(crate) fn decode_tool_call(update: &Value, started_at: i64) -> Option<ToolCall> {
    let call_id = update.get("toolCallId").and_then(Value::as_str)?.to_string();
    if call_id.is_empty() {
        return None;
    }
    let kind = decode_kind(update.get("kind").and_then(Value::as_str));
    let title = update.get("title").and_then(Value::as_str).map(str::to_string);
    let name = update
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .or_else(|| title.clone().filter(|title| !title.is_empty()))
        .unwrap_or_else(|| kind_name(kind).to_string());
    let status = update
        .get("status")
        .and_then(Value::as_str)
        .and_then(decode_status)
        .unwrap_or(ToolStatus::Pending);
    let input = non_null(update.get("rawInput")).cloned();
    let raw_output = non_null(update.get("rawOutput")).cloned();
    let locations_given = update.get("locations").and_then(Value::as_array);
    let locations = locations_given
        .map(|items| decode_locations(items))
        .unwrap_or_default();
    let items = update
        .get("content")
        .and_then(Value::as_array)
        .map(|items| decode_content(items))
        .unwrap_or_default();
    let (blocks, detail) = build_content(
        kind,
        &items,
        &locations,
        input.as_ref(),
        title.as_deref(),
        raw_output.as_ref(),
    );
    let locations = if locations_given.is_some() {
        locations
    } else {
        detail.locations()
    };
    let output = ToolOutput {
        raw: raw_output,
        blocks,
        error: None,
    };
    let mut call = ToolCall {
        identity: ToolIdentity { name, call_id },
        kind,
        title,
        locations,
        status,
        started_at: Some(started_at),
        input,
        metadata: None,
        output,
        detail,
    };
    call.output.error = failure_message(&call.status, call.output.raw.as_ref(), &call.output.blocks);
    Some(call)
}

/// Patch an existing call with one `tool_call_update`. Absent/null fields leave
/// their previous value; `content` and `locations` replace their collections.
pub(crate) fn apply_tool_update(call: &mut ToolCall, update: &Value) {
    let title_derives_identity = identity_derived_from_title(call);
    let kind_changed = update
        .get("kind")
        .and_then(Value::as_str)
        .is_some_and(|kind| decode_kind(Some(kind)) != call.kind);
    if let Some(kind) = update.get("kind").and_then(Value::as_str) {
        call.kind = decode_kind(Some(kind));
    }
    if let Some(status) = update.get("status").and_then(Value::as_str)
        && let Some(status) = decode_status(status)
    {
        call.status = status;
    }
    let title_update = update.get("title").and_then(Value::as_str);
    if let Some(title) = title_update {
        call.title = Some(title.to_string());
    }
    if let Some(name) = update.get("name").and_then(Value::as_str) {
        call.identity.name = name.to_string();
    } else if let Some(title) = title_update
        && title_derives_identity
    {
        // ACP's real wire carries `title` without the optional `name`; an
        // opaque panel renders `identity.name`, so a title update refreshes it
        // when the identity came from the title.
        call.identity.name = if title.is_empty() {
            kind_name(call.kind).to_string()
        } else {
            title.to_string()
        };
    }
    if let Some(input) = non_null(update.get("rawInput")) {
        call.input = Some(input.clone());
    }
    if let Some(raw_output) = non_null(update.get("rawOutput")) {
        call.output.raw = Some(raw_output.clone());
    }
    let mut items = current_items(call);
    let location_items = update.get("locations").and_then(Value::as_array);
    if let Some(content) = update.get("content").and_then(Value::as_array) {
        items = decode_content(content);
    } else if edits_are_location_only(call) && (location_items.is_some() || kind_changed) {
        // The FileEdits detail was synthesized from the old locations, not
        // from tool content; a locations or kind update derives the new shape
        // from the updated locations instead of turning the placeholder into
        // fake diff text.
        items.retain(|item| !matches!(item, DecodedItem::Diff(_)));
    }
    if let Some(locations) = location_items {
        call.locations = decode_locations(locations);
    }
    let (blocks, detail) = build_content(
        call.kind,
        &items,
        &call.locations,
        call.input.as_ref(),
        call.title.as_deref(),
        call.output.raw.as_ref(),
    );
    call.output.blocks = blocks;
    call.detail = detail;
    call.output.error = failure_message(&call.status, call.output.raw.as_ref(), &call.output.blocks);
}

fn non_null(value: Option<&Value>) -> Option<&Value> {
    value.filter(|value| !value.is_null())
}

fn identity_derived_from_title(call: &ToolCall) -> bool {
    match call.title.as_deref().filter(|title| !title.is_empty()) {
        Some(title) => call.identity.name == title,
        None => call.identity.name.is_empty() || call.identity.name == kind_name(call.kind),
    }
}

fn decode_kind(kind: Option<&str>) -> ToolKind {
    match kind {
        Some("read") => ToolKind::Read,
        Some("edit") => ToolKind::Edit,
        Some("delete") => ToolKind::Delete,
        Some("move") => ToolKind::Move,
        Some("search") => ToolKind::Search,
        Some("execute") => ToolKind::Execute,
        Some("think") => ToolKind::Think,
        Some("fetch") => ToolKind::Fetch,
        Some("switch_mode") => ToolKind::SwitchMode,
        None | Some(_) => ToolKind::Other,
    }
}

fn kind_name(kind: ToolKind) -> &'static str {
    match kind {
        ToolKind::Read => "read",
        ToolKind::Edit => "edit",
        ToolKind::Delete => "delete",
        ToolKind::Move => "move",
        ToolKind::Search => "search",
        ToolKind::Execute => "execute",
        ToolKind::Think => "think",
        ToolKind::Fetch => "fetch",
        ToolKind::SwitchMode => "switch_mode",
        ToolKind::Other => "other",
    }
}

fn decode_status(status: &str) -> Option<ToolStatus> {
    match status {
        "pending" => Some(ToolStatus::Pending),
        "in_progress" => Some(ToolStatus::Running),
        "completed" => Some(ToolStatus::Completed),
        "failed" => Some(ToolStatus::Error),
        "" => None,
        other => Some(ToolStatus::Other(other.to_string())),
    }
}

fn decode_locations(items: &[Value]) -> Vec<ToolLocation> {
    items
        .iter()
        .filter_map(|item| {
            let path = item.get("path").and_then(Value::as_str)?;
            let line = item
                .get("line")
                .and_then(Value::as_u64)
                .and_then(|line| u32::try_from(line).ok());
            Some(ToolLocation {
                path: path.to_string(),
                line,
            })
        })
        .collect()
}

fn decode_content(items: &[Value]) -> Vec<DecodedItem> {
    items
        .iter()
        .filter_map(|item| match item.get("type").and_then(Value::as_str) {
            Some("content") => item
                .get("content")
                .map(|content| DecodedItem::Block(decode_content_block(content))),
            Some("diff") => decode_diff(item).map(DecodedItem::Diff),
            Some("terminal") => item.get("terminalId").and_then(Value::as_str).map(|id| {
                DecodedItem::Block(ContentBlock::Terminal {
                    terminal_id: id.to_string(),
                    output: String::new(),
                    truncated: false,
                })
            }),
            Some("session") => item
                .get("sessionId")
                .and_then(Value::as_str)
                .map(|id| DecodedItem::Block(ContentBlock::SessionReference(id.to_string()))),
            Some(_) => Some(DecodedItem::Block(ContentBlock::Other(item.clone()))),
            None => Some(DecodedItem::Block(ContentBlock::Other(item.clone()))),
        })
        .collect()
}

fn decode_content_block(block: &Value) -> ContentBlock {
    match block.get("type").and_then(Value::as_str) {
        Some("text") => ContentBlock::Text(
            block
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        ),
        _ => ContentBlock::Other(block.clone()),
    }
}

fn decode_diff(item: &Value) -> Option<FileEdit> {
    let path = item.get("path").and_then(Value::as_str)?.to_string();
    let old_text = item.get("oldText").and_then(Value::as_str);
    let new_text = item.get("newText").and_then(Value::as_str).unwrap_or("");
    // ACP's diff carries no action; absence of oldText is an addition, and a
    // present oldText is an edit (including an edit whose new content is empty).
    let action = match old_text {
        None => FileAction::Add,
        Some(_) => FileAction::Update,
    };
    let diff = unified_hunk(old_text.unwrap_or(""), new_text);
    Some(FileEdit {
        path,
        action,
        rename_to: None,
        diff,
    })
}

fn current_items(call: &ToolCall) -> Vec<DecodedItem> {
    let mut items: Vec<DecodedItem> = call
        .output
        .blocks
        .iter()
        .cloned()
        .map(DecodedItem::Block)
        .collect();
    if let ToolDetail::FileEdits(edits) = &call.detail {
        items.extend(edits.iter().cloned().map(DecodedItem::Diff));
    }
    items
}

fn edits_are_location_only(call: &ToolCall) -> bool {
    matches!(
        &call.detail,
        ToolDetail::FileEdits(edits)
            if !edits.is_empty() && edits.iter().all(|edit| edit.diff.is_none())
    )
}

fn build_content(
    kind: ToolKind,
    items: &[DecodedItem],
    locations: &[ToolLocation],
    input: Option<&Value>,
    title: Option<&str>,
    raw_output: Option<&Value>,
) -> (Vec<ContentBlock>, ToolDetail) {
    let mut edits: Vec<FileEdit> = items
        .iter()
        .filter_map(|item| match item {
            DecodedItem::Diff(edit) => Some(edit.clone()),
            DecodedItem::Block(_) => None,
        })
        .collect();
    let has_renderable_block = items.iter().any(|item| {
        matches!(
            item,
            DecodedItem::Block(ContentBlock::Text(_))
                | DecodedItem::Block(ContentBlock::Terminal { .. })
                | DecodedItem::Block(ContentBlock::SessionReference(_))
        )
    });
    if edits.is_empty()
        && matches!(kind, ToolKind::Edit | ToolKind::Delete | ToolKind::Move)
        && !has_renderable_block
    {
        edits = location_edits(kind, locations);
    }
    let use_edit_detail = matches!(kind, ToolKind::Edit | ToolKind::Delete | ToolKind::Move)
        && !edits.is_empty()
        && !has_renderable_block;
    let mut blocks = Vec::new();
    for item in items {
        match item {
            DecodedItem::Block(block) => blocks.push(block.clone()),
            DecodedItem::Diff(edit) if !use_edit_detail => {
                blocks.push(ContentBlock::Text(render_edit_text(edit)));
            }
            DecodedItem::Diff(_) => {}
        }
    }
    let detail = if use_edit_detail {
        ToolDetail::FileEdits(merge_file_edits(edits))
    } else {
        derive_detail(kind, locations, input, title, raw_output)
    };
    (blocks, detail)
}

fn location_edits(kind: ToolKind, locations: &[ToolLocation]) -> Vec<FileEdit> {
    let action = match kind {
        ToolKind::Delete => FileAction::Delete,
        ToolKind::Move => FileAction::Rename,
        _ => FileAction::Update,
    };
    locations
        .iter()
        .filter(|location| !location.path.is_empty())
        .map(|location| FileEdit {
            path: location.path.clone(),
            action,
            rename_to: None,
            diff: None,
        })
        .collect()
}

fn derive_detail(
    kind: ToolKind,
    locations: &[ToolLocation],
    input: Option<&Value>,
    title: Option<&str>,
    raw_output: Option<&Value>,
) -> ToolDetail {
    match kind {
        ToolKind::Read => ToolDetail::Read {
            path: read_path(locations, input),
            preview: None,
            directory: false,
            image: false,
        },
        ToolKind::Search => ToolDetail::Search {
            query: search_query(input),
            matches: None,
            scope: SearchScope::Content,
        },
        ToolKind::Execute => ToolDetail::Command {
            command: command_text(input, title),
            cwd: command_cwd(input),
            description: title.filter(|title| !title.is_empty()).map(str::to_string),
            exit: output_exit(raw_output),
            timeout: output_timeout(raw_output),
        },
        ToolKind::Fetch => ToolDetail::None,
        _ => ToolDetail::Opaque,
    }
}

fn read_path(locations: &[ToolLocation], input: Option<&Value>) -> Option<String> {
    locations
        .first()
        .map(|location| location.path.clone())
        .or_else(|| input_text(input, &["path", "filePath"]))
}

fn search_query(input: Option<&Value>) -> Option<String> {
    input
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| input_text(input, &["query", "pattern", "q", "search"]))
}

fn command_text(input: Option<&Value>, title: Option<&str>) -> String {
    input
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| input_text(input, &["command", "cmd"]))
        .or_else(|| title.filter(|title| !title.is_empty()).map(str::to_string))
        .unwrap_or_default()
}

fn command_cwd(input: Option<&Value>) -> Option<String> {
    input_text(input, &["cwd", "workdir", "directory"])
}

fn input_text(input: Option<&Value>, keys: &[&str]) -> Option<String> {
    let input = input?;
    if let Some(text) = input.as_str() {
        return Some(text.to_string());
    }
    keys.iter().find_map(|key| {
        input
            .get(*key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    })
}

fn output_exit(raw_output: Option<&Value>) -> Option<i64> {
    let output = raw_output?;
    ["exitCode", "exit_code", "exit"]
        .iter()
        .find_map(|key| output.get(*key).and_then(Value::as_i64))
}

fn output_timeout(raw_output: Option<&Value>) -> bool {
    let Some(output) = raw_output else {
        return false;
    };
    ["timeout", "timedOut", "timed_out"]
        .iter()
        .any(|key| output.get(*key).and_then(Value::as_bool) == Some(true))
}

fn render_edit_text(edit: &FileEdit) -> String {
    let new_path = edit.rename_to.as_deref().unwrap_or(&edit.path);
    let mut out = format!("--- {}\n+++ {}\n", edit.path, new_path);
    if let Some(diff) = &edit.diff {
        out.push_str(diff);
    }
    out
}

fn failure_message(
    status: &ToolStatus,
    raw_output: Option<&Value>,
    blocks: &[ContentBlock],
) -> Option<String> {
    if !status.is_failure() {
        return None;
    }
    if let Some(output) = raw_output {
        let error_message = output.get("error").and_then(|error| {
            error
                .as_str()
                .or_else(|| error.get("message").and_then(Value::as_str))
        });
        if let Some(message) = error_message
            .or_else(|| output.get("message").and_then(Value::as_str))
            .filter(|message| !message.is_empty())
        {
            return Some(message.to_string());
        }
        let has_text = blocks
            .iter()
            .any(|block| matches!(block, ContentBlock::Text(text) if !text.is_empty()));
        if !has_text && let Some(text) = output.as_str().filter(|text| !text.is_empty()) {
            return Some(text.to_string());
        }
    }
    None
}

/// The synthesis of one ACP `diff` content item (`oldText`/`newText`) into the
/// neutral hunk body [`FileEdit`] carries. The whole file is one hunk: old lines
/// then new lines; a file with no old text is an addition.
fn unified_hunk(old: &str, new: &str) -> Option<String> {
    let old_lines = split_lines(old);
    let new_lines = split_lines(new);
    if old_lines == new_lines {
        return None;
    }
    let old_start = if old_lines.is_empty() { 0 } else { 1 };
    let new_start = if new_lines.is_empty() { 0 } else { 1 };
    let mut out = format!(
        "@@ -{old_start},{} +{new_start},{} @@",
        old_lines.len(),
        new_lines.len()
    );
    for line in old_lines {
        out.push('\n');
        out.push('-');
        out.push_str(line);
    }
    for line in new_lines {
        out.push('\n');
        out.push('+');
        out.push_str(line);
    }
    Some(out)
}

fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    lines
}
