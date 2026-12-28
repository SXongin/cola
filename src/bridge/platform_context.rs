//! Platform Context injected once per Session (issue #1306).
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};

use crate::bridge::handles::TurnHandles;
use crate::state::{ClientScoped, STATE_FORMAT_VERSION};

pub(crate) const COLA_CONTEXT: &str = concat!(
    "[cola] You're in cola, replying via a live Feishu interactive card; the user reads it in Feishu, often on mobile.\n",
    "[cola] Put key commands, errors and results in the reply instead of relying on the user inspecting your host or local paths. ",
    "Tool panels show on the card, and tool-returned files/images are delivered by cola when Feishu accepts them; ",
    "oversized files are not sent. Markdown images can't upload local files."
);

pub(crate) const CONTEXT_SEPARATOR: &str = "\n\n";
const MAX_INJECTED_MESSAGES_PER_SESSION: usize = 64;

#[derive(Default, Serialize, Deserialize)]
struct PlatformContextFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    messages: ClientScoped<Vec<String>>,
}

struct Delivered {
    path: PathBuf,
    client_id: String,
    sessions: HashSet<String>,
    messages: ClientScoped<Vec<String>>,
}

/// Process-local Sessions plus persisted injected message ids (for display).
pub(crate) struct PlatformContextState {
    delivered: Mutex<Delivered>,
    write: Mutex<()>,
}

pub(crate) type PlatformContextHandle = Arc<PlatformContextState>;

fn lock(state: &PlatformContextState) -> std::sync::MutexGuard<'_, Delivered> {
    state.delivered.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn open_delivered(path: PathBuf, client_id: &str) -> anyhow::Result<PlatformContextHandle> {
    let read = crate::bridge::sidecar::read_versioned(&path, "Platform Context");
    let rewrite = matches!(
        read,
        crate::bridge::sidecar::VersionedRead::Legacy(_) | crate::bridge::sidecar::VersionedRead::Previous(_)
    );
    let messages = match read {
        crate::bridge::sidecar::VersionedRead::Missing
        | crate::bridge::sidecar::VersionedRead::Unreadable
        | crate::bridge::sidecar::VersionedRead::Corrupt => ClientScoped::default(),
        crate::bridge::sidecar::VersionedRead::Unsupported(version) => {
            anyhow::bail!(
                "{} declares unsupported format version {version} (this build writes {}); \
                 refusing to read it as version 0",
                path.display(),
                STATE_FORMAT_VERSION
            );
        }
        crate::bridge::sidecar::VersionedRead::Legacy(raw)
        | crate::bridge::sidecar::VersionedRead::Previous(raw)
        | crate::bridge::sidecar::VersionedRead::Current(raw) => {
            match serde_json::from_str::<PlatformContextFile>(&raw) {
                Ok(file) => file.messages,
                Err(error) => {
                    tracing::warn!(
                        "could not parse {} ({error}); starting with an empty Platform Context record",
                        path.display()
                    );
                    ClientScoped::default()
                }
            }
        }
    };
    if rewrite {
        let file = PlatformContextFile {
            version: STATE_FORMAT_VERSION,
            messages: messages.clone(),
        };
        crate::bridge::sidecar::store(&path, "Platform Context", &file, false);
    }
    Ok(Arc::new(PlatformContextState {
        delivered: Mutex::new(Delivered {
            path,
            client_id: client_id.to_string(),
            sessions: HashSet::new(),
            messages,
        }),
        write: Mutex::new(()),
    }))
}

fn persist(state: &PlatformContextState) {
    let _write = state.write.lock().unwrap_or_else(PoisonError::into_inner);
    let delivered = lock(state);
    let file = PlatformContextFile {
        version: STATE_FORMAT_VERSION,
        messages: delivered.messages.clone(),
    };
    crate::bridge::sidecar::store(
        &delivered.path,
        "Platform Context",
        &file,
        file.messages.is_empty(),
    );
}

fn record_message(delivered: &mut Delivered, session_id: &str, message_id: &str) {
    let client_id = delivered.client_id.clone();
    let ids = delivered.messages.entry_mut(&client_id, session_id);
    if !ids.iter().any(|id| id == message_id) {
        ids.push(message_id.to_string());
        let over = ids.len().saturating_sub(MAX_INJECTED_MESSAGES_PER_SESSION);
        if over > 0 {
            ids.drain(..over);
        }
    }
}

/// Prefix a Session's first prompt with the fixed facts.
pub(crate) fn with_platform_context(text: &str) -> String {
    format!("{COLA_CONTEXT}{CONTEXT_SEPARATOR}{text}")
}

/// Remove the exact injected prefix from a persisted user prompt for display.
pub(crate) fn strip_platform_context(text: &str) -> &str {
    text.strip_prefix(COLA_CONTEXT)
        .and_then(|rest| rest.strip_prefix(CONTEXT_SEPARATOR))
        .unwrap_or(text)
}

pub(crate) fn session_sent(state: &PlatformContextHandle, session_id: &str) -> bool {
    lock(state).sessions.contains(session_id)
}

pub(crate) fn message_was_injected(
    state: &PlatformContextHandle,
    session_id: &str,
    message_id: &str,
) -> bool {
    let delivered = lock(state);
    delivered
        .messages
        .get(&delivered.client_id, session_id)
        .is_some_and(|ids| ids.iter().any(|id| id == message_id))
}

/// The prompt text to submit: prefixed until this Session has accepted it once.
pub(crate) fn prompt_text_for(handles: &TurnHandles, session_id: &str, text: &str) -> String {
    if session_sent(&handles.platform_context, session_id) {
        text.to_string()
    } else {
        with_platform_context(text)
    }
}

/// Record an accepted prompt synchronously, before any later await can cancel
/// the Turn and lose the mark (the next prompt would inject a second copy).
pub(crate) fn note(handles: &TurnHandles, session_id: &str, message_id: &str, accepted: bool) {
    if accepted {
        let inserted = {
            let mut delivered = lock(&handles.platform_context);
            if delivered.sessions.insert(session_id.to_string()) {
                record_message(&mut delivered, session_id, message_id);
                true
            } else {
                false
            }
        };
        if inserted {
            persist(&handles.platform_context);
        }
    }
}
