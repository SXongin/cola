//! ACP `compaction_update` / `compaction_summary_chunk` mapping onto the
//! neutral [`Compaction`] fact (ADR-0082, ADR-0147 decision 6). The first
//! notification for a `compactionId` creates the running entry and fixes its
//! timeline position; later notifications patch that same entry.

use serde_json::Value;

use crate::backend::{Compaction, CompactionReason, CompactionStatus};

pub(crate) fn in_progress_compaction() -> Compaction {
    Compaction {
        status: CompactionStatus::Running,
        // ACP carries no reason field; an agent-initiated compaction is the
        // automatic path. A manual request is cola's own write surface.
        reason: CompactionReason::Auto,
        summary: String::new(),
        usage: None,
        error: None,
        recent: String::new(),
    }
}

/// One validated `compaction_update` patch, decoded before a row is created so
/// a no-op or malformed payload cannot leave a phantom Running entry behind.
pub(crate) struct CompactionUpdate {
    status: CompactionStatus,
    summary: Option<Option<String>>,
    error: Option<Option<String>>,
}

/// Decode one `compaction_update`; `None` when it carries no valid status
/// (ACP requires one) or an empty status string.
pub(crate) fn decode_compaction_update(update: &Value) -> Option<CompactionUpdate> {
    let raw_status = update
        .get("status")
        .and_then(Value::as_str)
        .filter(|status| !status.is_empty())?;
    let status = decode_status(raw_status);
    let summary = match update.get("summary") {
        Some(Value::Null) => Some(None),
        Some(Value::Array(_)) => Some(Some(content_blocks_text(update.get("summary")?))),
        _ => None,
    };
    let error = match update.get("error") {
        Some(Value::Null) => Some(None),
        Some(Value::String(text)) => Some(Some(text.clone())),
        _ => None,
    };
    Some(CompactionUpdate {
        status,
        summary,
        error,
    })
}

/// Apply one validated patch: status always replaces; summary/error patch with
/// omission-unchanged, null-clear and value-replace semantics.
pub(crate) fn apply_compaction_update(fact: &mut Compaction, update: &CompactionUpdate) {
    fact.status = update.status.clone();
    if let Some(summary) = &update.summary {
        fact.summary = summary.clone().unwrap_or_default();
    }
    if let Some(error) = &update.error {
        fact.error = error.clone();
    }
}

/// The text one `compaction_summary_chunk` carries, when its content block is
/// non-empty text this build models.
pub(crate) fn summary_chunk_text(update: &Value) -> Option<String> {
    update
        .get("content")
        .and_then(content_block_text)
        .filter(|text| !text.is_empty())
}

/// Append one `compaction_summary_chunk`'s content block text.
pub(crate) fn append_summary_chunk(fact: &mut Compaction, update: &Value) -> bool {
    let Some(text) = summary_chunk_text(update) else {
        return false;
    };
    fact.summary.push_str(&text);
    true
}

fn decode_status(status: &str) -> CompactionStatus {
    match status {
        "in_progress" => CompactionStatus::Running,
        "completed" => CompactionStatus::Completed,
        "failed" => CompactionStatus::Failed,
        other => CompactionStatus::Other(other.to_string()),
    }
}

fn content_blocks_text(value: &Value) -> String {
    value
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(content_block_text)
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

fn content_block_text(block: &Value) -> Option<String> {
    match block.get("type").and_then(Value::as_str) {
        Some("text") => block.get("text").and_then(Value::as_str).map(str::to_string),
        Some("resource") => block
            .get("resource")
            .and_then(|resource| resource.get("text"))
            .and_then(Value::as_str)
            .map(str::to_string),
        _ => None,
    }
}
