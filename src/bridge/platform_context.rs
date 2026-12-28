//! Platform Context injected once per Session (issue #1306).
use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};

use crate::bridge::handles::TurnHandles;

pub(crate) const COLA_CONTEXT: &str = concat!(
    "[cola] You're in cola, replying via a live Feishu interactive card; the user reads it in Feishu, often on mobile.\n",
    "[cola] Put key commands, errors and results in the reply instead of relying on the user inspecting your host or local paths. ",
    "Tool panels show on the card, and tool-returned files/images are delivered by cola when Feishu accepts them; ",
    "oversized files are not sent. Markdown images can't upload local files."
);

pub(crate) const CONTEXT_SEPARATOR: &str = "\n\n";

/// Process-local record of the Sessions and user messages that received it.
#[derive(Default)]
pub(crate) struct Delivered {
    pub(crate) sessions: HashSet<String>,
    pub(crate) messages: HashSet<String>,
}

pub(crate) type DeliveredHandle = Arc<Mutex<Delivered>>;

pub(crate) fn delivered_handle() -> DeliveredHandle {
    Arc::new(Mutex::new(Delivered::default()))
}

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

pub(crate) fn message_was_injected(state: &DeliveredHandle, message_id: &str) -> bool {
    state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .messages
        .contains(message_id)
}

/// The prompt text to submit: prefixed until this Session has accepted it once.
pub(crate) fn prompt_text_for(handles: &TurnHandles, session_id: &str, text: &str) -> String {
    let delivered = handles
        .platform_context
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if delivered.sessions.contains(session_id) {
        text.to_string()
    } else {
        with_cola_context(text)
    }
}

/// Record an accepted prompt synchronously, before any later await can cancel
/// the Turn and lose the mark (the next prompt would inject a second copy).
pub(crate) fn note(handles: &TurnHandles, session_id: &str, message_id: &str, accepted: bool) {
    if accepted {
        let mut delivered = handles
            .platform_context
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if delivered.sessions.insert(session_id.to_string()) {
            delivered.messages.insert(message_id.to_string());
        }
    }
}
