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

/// Apply one `compaction_update` payload to its fact. Returns `false` when the
/// payload carries no usable status and no summary/error patch.
pub(crate) fn apply_compaction_update(fact: &mut Compaction, update: &Value) -> bool {
    let mut changed = false;
    let raw_status = update.get("status").and_then(Value::as_str);
    if let Some(raw_status) = raw_status {
        let (status, default_error) = decode_status(raw_status);
        fact.status = status;
        if let Some(error) = default_error
            && fact.error.is_none()
        {
            fact.error = Some(error);
        }
        changed = true;
    }
    if let Some(summary) = update.get("summary") {
        if summary.is_null() {
            fact.summary.clear();
            changed = true;
        } else if summary.is_array() {
            fact.summary = content_blocks_text(summary);
            changed = true;
        }
    }
    if let Some(error) = update.get("error") {
        fact.error = match error {
            Value::Null => None,
            Value::String(text) => Some(text.clone()),
            _ => fact.error.clone(),
        };
        changed = true;
    }
    changed
}

/// The text one `compaction_summary_chunk` carries, when its content block is
/// text this build models.
pub(crate) fn summary_chunk_text(update: &Value) -> Option<String> {
    update.get("content").and_then(content_block_text)
}

/// Append one `compaction_summary_chunk`'s content block text.
pub(crate) fn append_summary_chunk(fact: &mut Compaction, update: &Value) -> bool {
    let Some(text) = summary_chunk_text(update) else {
        return false;
    };
    fact.summary.push_str(&text);
    true
}

fn decode_status(status: &str) -> (CompactionStatus, Option<String>) {
    match status {
        "in_progress" => (CompactionStatus::Running, None),
        "completed" => (CompactionStatus::Completed, None),
        "failed" => (CompactionStatus::Failed, None),
        "cancelled" => (CompactionStatus::Failed, Some("cancelled".to_string())),
        other => (
            CompactionStatus::Failed,
            Some(format!("compaction status `{other}`")),
        ),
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
