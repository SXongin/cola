//! Platform Context injected once per Session (issue #1306).
use crate::bridge::handles::TurnHandles;

pub(crate) const COLA_CONTEXT: &str = concat!(
    "[cola] You're in cola, replying via a live Feishu interactive card; the user reads it in Feishu, often on mobile.\n",
    "[cola] Put key commands, errors and results in the reply instead of relying on the user inspecting your host or local paths. ",
    "Tool panels show on the card, and tool-returned files/images are delivered by cola; Markdown images can't upload local files."
);

pub(crate) const CONTEXT_SEPARATOR: &str = "\n\n";

/// Prefix a Session's first prompt with the fixed facts.
pub(crate) fn with_cola_context(text: &str) -> String {
    format!("{COLA_CONTEXT}{CONTEXT_SEPARATOR}{text}")
}

/// Remove the exact injected prefix from a persisted user prompt for display.
pub(crate) fn strip_cola_context(text: &str) -> &str {
    text.strip_prefix(COLA_CONTEXT)
        .and_then(|rest| rest.strip_prefix(CONTEXT_SEPARATOR))
        .unwrap_or(text)
}

/// The prompt text to submit: prefixed until this Session has accepted it once.
pub(crate) async fn prompt_text_for(handles: &TurnHandles, session_id: &str, text: &str) -> String {
    if handles.context_sent.lock().await.contains(session_id) {
        text.to_string()
    } else {
        with_cola_context(text)
    }
}

/// Record the prompt outcome: mark delivered only on success; return `is_err`.
pub(crate) async fn finish_prompt(
    handles: &TurnHandles,
    session_id: &str,
    result: &crate::error::Result<()>,
) -> bool {
    if result.is_ok() {
        handles.context_sent.lock().await.insert(session_id.to_string());
    }
    result.is_err()
}
