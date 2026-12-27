//! Bounded, payload-free rendering of abandoned Codex server requests (#1298).

const ABANDONED_NAMED_MAX: usize = 12;
const TRACE_VALUE_MAX: usize = 120;

/// One abandoned server request, named without its payload.
pub(super) fn abandoned_summary(key: Option<&str>, method: &str, thread_id: Option<&str>) -> String {
    let mut summary = format!(
        "{} `{}`",
        key.map(clip).unwrap_or_else(|| "<no id>".to_string()),
        clip(method)
    );
    if let Some(thread_id) = thread_id {
        summary.push_str(&format!(" (thread {})", clip(thread_id)));
    }
    summary
}

/// Warn when the connection closes with unanswered requests; whether a later
/// reattach replays them is unknown here.
pub(super) fn warn_abandoned(abandoned: &mut Vec<String>) {
    if abandoned.is_empty() {
        return;
    }
    abandoned.sort();
    let total = abandoned.len();
    if abandoned.len() > ABANDONED_NAMED_MAX {
        abandoned.truncate(ABANDONED_NAMED_MAX);
        abandoned.push(format!("... +{} more", total - ABANDONED_NAMED_MAX));
    }
    tracing::warn!(
        "codex connection closed with {total} unanswered server request(s); cola cannot answer them on this connection — if a reattach does not replay them, answer them in a native Codex client or re-trigger: {}",
        abandoned.join("; ")
    );
}

/// Clip a traced scalar by **chars**, never bytes, so a UTF-8 value cannot be
/// split; control characters (and Unicode line separators) become `�` so no
/// server-supplied value can forge a second physical log line.
pub(super) fn clip(value: &str) -> String {
    let mut clipped = String::new();
    for (count, ch) in value.chars().enumerate() {
        if count == TRACE_VALUE_MAX {
            clipped.push('…');
            break;
        }
        clipped.push(if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
            '�'
        } else {
            ch
        });
    }
    clipped
}
