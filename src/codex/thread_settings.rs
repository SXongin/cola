//! Server-owned Thread Settings for Codex (ADR-0142).
//!
//! The two exposed fields — `approvalPolicy` and `sandbox` — are authoritative
//! server facts, read from `thread/start` / `thread/resume` responses and
//! `thread/settings/updated` broadcasts. A missing or unknown value stays
//! unknown; cola never fills it from a daemon default. Explicit mutation uses
//! `thread/settings/update` only when the running server's detected surface
//! exposes that optional method, and sends only the changed fields.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use crate::backend::ModelIdentity;
use crate::backend::types::{
    ThreadSettingChoice, ThreadSettingField, ThreadSettingKind, ThreadSettingRisk, ThreadSettings,
    ThreadSettingsPatch,
};
use crate::error::{BridgeError, Result};

use super::backend::{Projections, SubscriptionState, client_error};
use super::client::CodexClient;
use super::read_model::ThreadProjection;

/// The optional client method that mutates a loaded thread's settings.
pub(crate) const UPDATE_METHOD: &str = "thread/settings/update";

/// How long the `thread/settings/update` request itself may wait for its
/// JSON-RPC response before the update fails as timed out.
const UPDATE_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a confirmed update waits for an in-flight adoption/paging phase to
/// settle before starting (or while enforcing) the confirmation deadline.
const UPDATE_SETTLE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long an update waits for the confirming `thread/settings/updated`.
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(2);

/// Poll interval while waiting for the confirming broadcast.
const CONFIRM_POLL: Duration = Duration::from_millis(10);

/// The two thread-level facts cola reads from the server.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ObservedThreadSettings {
    pub(crate) approval_policy: Option<&'static str>,
    pub(crate) sandbox: Option<&'static str>,
}

impl ObservedThreadSettings {
    /// Merge a newer `thread/settings/updated` broadcast into this fact.
    ///
    /// Only setting fields the notification **carries** replace the held
    /// value: a model-only broadcast (no `approvalPolicy` / `sandboxPolicy`
    /// keys) preserves both settings. A field carried as null or with an
    /// unrecognised value is reported unknown (`None`), never silently kept as
    /// a stale known value.
    pub(crate) fn merge_notification(&self, settings: &Value) -> Self {
        Self {
            approval_policy: if settings.get("approvalPolicy").is_some() {
                decode_approval_policy(settings.get("approvalPolicy"))
            } else {
                self.approval_policy
            },
            sandbox: if settings.get("sandboxPolicy").is_some() {
                decode_sandbox(settings.get("sandboxPolicy"))
            } else if settings.get("sandbox").is_some() {
                decode_sandbox(settings.get("sandbox"))
            } else {
                self.sandbox
            },
        }
    }

    fn matches_patch(&self, patch: &ThreadSettingsPatch) -> bool {
        let matches = |wanted: &Option<String>, current: Option<&str>| match wanted.as_deref() {
            Some(value) => current == Some(value),
            None => true,
        };
        matches(&patch.approval_policy, self.approval_policy) && matches(&patch.sandbox, self.sandbox)
    }
}

/// Map a wire `approvalPolicy` value onto the neutral choice value.
pub(crate) fn decode_approval_policy(value: Option<&Value>) -> Option<&'static str> {
    let Value::String(raw) = value? else {
        return None;
    };
    match raw.as_str() {
        "untrusted" => Some("untrusted"),
        "on-request" => Some("on-request"),
        "never" => Some("never"),
        _ => None,
    }
}

/// Map a wire sandbox shape onto the neutral choice value. Codex's response is
/// a tagged object (`{"type":"readOnly",…}`); a plain string is accepted too
/// so a fixture or a simpler server is decoded safely rather than guessed.
pub(crate) fn decode_sandbox(value: Option<&Value>) -> Option<&'static str> {
    let value = value?;
    let raw = match value {
        Value::String(raw) => raw.as_str(),
        Value::Object(map) => map.get("type")?.as_str()?,
        _ => return None,
    };
    match raw {
        "read-only" | "readOnly" => Some("read-only"),
        "workspace-write" | "workspaceWrite" => Some("workspace-write"),
        "danger-full-access" | "dangerFullAccess" => Some("danger-full-access"),
        _ => None,
    }
}

fn approval_choices() -> Vec<ThreadSettingChoice> {
    [
        ("untrusted", "不可信", ThreadSettingRisk::Direct),
        ("on-request", "按需询问", ThreadSettingRisk::Direct),
        ("never", "从不询问", ThreadSettingRisk::ConfirmationRequired),
    ]
    .into_iter()
    .map(|(value, label, risk)| ThreadSettingChoice {
        value: value.to_string(),
        label: label.to_string(),
        risk,
    })
    .collect()
}

fn sandbox_choices() -> Vec<ThreadSettingChoice> {
    [
        ("read-only", "只读", ThreadSettingRisk::Direct),
        ("workspace-write", "工作区可写", ThreadSettingRisk::Direct),
        (
            "danger-full-access",
            "完全放行",
            ThreadSettingRisk::ConfirmationRequired,
        ),
    ]
    .into_iter()
    .map(|(value, label, risk)| ThreadSettingChoice {
        value: value.to_string(),
        label: label.to_string(),
        risk,
    })
    .collect()
}

/// Build the neutral capability view from one converted read.
pub(crate) fn view(settings: ObservedThreadSettings, update_available: bool) -> ThreadSettings {
    ThreadSettings {
        fields: vec![
            ThreadSettingField {
                kind: ThreadSettingKind::ApprovalPolicy,
                current: settings.approval_policy.map(str::to_string),
                choices: approval_choices(),
            },
            ThreadSettingField {
                kind: ThreadSettingKind::Sandbox,
                current: settings.sandbox.map(str::to_string),
                choices: sandbox_choices(),
            },
        ],
        update_available,
    }
}

/// Read the current Thread Settings view for a Session.
pub(crate) async fn read(client: &CodexClient, session_id: &str) -> Result<Option<ThreadSettings>> {
    // An idle-detached thread stays read-only and must not resume (#1442).
    // Its cache may predate a peer's change, so present the fields as unknown
    // rather than stale current facts; `/card` then omits its mode line.
    if client.projections.is_detached(session_id) {
        return Ok(Some(view(
            ObservedThreadSettings::default(),
            client.settings_update_available(),
        )));
    }
    // Cached start facts are not a subscription: ensure the live thread
    // subscription (or resume the thread) so a peer's change made between
    // `thread/start` and this read is reflected. A never-run thread answers
    // NoHistoryYet and keeps its start facts.
    client
        .ensure_subscription(session_id)
        .await
        .map_err(client_error)?;
    // The bounded initial wait may return while adoption/paging is still in
    // flight. Until it settles, cached start values are not authoritative.
    if client.projections.state(session_id) == Some(SubscriptionState::Adopting) {
        return Ok(Some(view(
            ObservedThreadSettings::default(),
            client.settings_update_available(),
        )));
    }
    let observed = client.projections.thread_settings(session_id).unwrap_or_default();
    Ok(Some(view(observed, client.settings_update_available())))
}

/// Apply a partial Thread Settings update, sending only the named fields and
/// waiting for the server's `thread/settings/updated` confirmation.
pub(crate) async fn update(
    client: &CodexClient,
    session_id: &str,
    patch: &ThreadSettingsPatch,
) -> Result<Option<ThreadSettings>> {
    if !client.settings_update_available() {
        return Err(BridgeError::Client {
            client: "codex",
            detail: format!(
                "{UPDATE_METHOD} is not available on this codex app-server \
                 (the experimental settings surface was not detected)"
            ),
        });
    }
    if patch.is_empty() {
        return read(client, session_id).await;
    }
    client
        .ensure_subscription(session_id)
        .await
        .map_err(client_error)?;
    let mut params = json!({ "threadId": session_id });
    if let Some(approval) = patch.approval_policy.as_deref() {
        if !matches!(approval, "untrusted" | "on-request" | "never") {
            return Err(invalid_setting("approvalPolicy", approval));
        }
        params["approvalPolicy"] = json!(approval);
    }
    if let Some(sandbox) = patch.sandbox.as_deref() {
        params["sandboxPolicy"] =
            sandbox_policy(sandbox).ok_or_else(|| invalid_setting("sandbox", sandbox))?;
    }
    tokio::time::timeout(UPDATE_TIMEOUT, client.connection().request(UPDATE_METHOD, params))
        .await
        .map_err(|_| BridgeError::Client {
            client: "codex",
            detail: format!(
                "{UPDATE_METHOD} timed out after {UPDATE_TIMEOUT:?}; the server did not answer \
                 the update request"
            ),
        })?
        .map_err(client_error)?;
    // The confirming broadcast can queue behind initial history paging; do
    // not let slow paging consume the confirmation deadline. Wait until the
    // subscription is settled (or the queued broadcast already confirmed).
    let settle_deadline = tokio::time::Instant::now() + UPDATE_SETTLE_TIMEOUT;
    loop {
        let observed = client.projections.thread_settings(session_id);
        if observed.is_some_and(|observed| observed.matches_patch(patch)) {
            return Ok(Some(view(
                observed.unwrap_or_default(),
                client.settings_update_available(),
            )));
        }
        let state = client.projections.state(session_id);
        let unsettled = matches!(
            state,
            Some(SubscriptionState::Adopting | SubscriptionState::PagingIncomplete { .. })
        );
        if !unsettled {
            break;
        }
        if tokio::time::Instant::now() >= settle_deadline {
            return Err(BridgeError::Client {
                client: "codex",
                detail: format!(
                    "{UPDATE_METHOD} was acknowledged but the thread subscription did not settle \
                     within {UPDATE_SETTLE_TIMEOUT:?} to confirm thread/settings/updated"
                ),
            });
        }
        tokio::time::sleep(CONFIRM_POLL).await;
    }
    let deadline = tokio::time::Instant::now() + CONFIRM_TIMEOUT;
    loop {
        let observed = client.projections.thread_settings(session_id);
        if observed.is_some_and(|observed| observed.matches_patch(patch)) {
            return Ok(Some(view(
                observed.unwrap_or_default(),
                client.settings_update_available(),
            )));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(BridgeError::Client {
                client: "codex",
                detail: format!(
                    "{UPDATE_METHOD} was acknowledged but no confirming thread/settings/updated \
                     arrived within {CONFIRM_TIMEOUT:?}"
                ),
            });
        }
        tokio::time::sleep(CONFIRM_POLL).await;
    }
}

fn sandbox_policy(value: &str) -> Option<Value> {
    let kind = match value {
        "read-only" => "readOnly",
        "workspace-write" => "workspaceWrite",
        "danger-full-access" => "dangerFullAccess",
        _ => return None,
    };
    Some(json!({ "type": kind }))
}

fn invalid_setting(field: &str, value: &str) -> BridgeError {
    BridgeError::Client {
        client: "codex",
        detail: format!("invalid thread setting `{field}` value `{value}`"),
    }
}

impl Projections {
    /// Record the Thread Settings an authoritative `thread/start` or
    /// `thread/resume` response reported, ordered at the receipt boundary
    /// taken before that request.
    pub(crate) fn remember_thread_settings(
        &self,
        thread_id: &str,
        settings: ObservedThreadSettings,
        boundary_seq: u64,
    ) {
        let projection = self
            .threads
            .lock()
            .expect("codex projections")
            .entry(thread_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(ThreadProjection::new(thread_id))))
            .clone();
        projection
            .lock()
            .expect("codex projection")
            .observe_thread_settings(settings, boundary_seq);
    }

    /// The last observed Thread Settings fact, `None` before any read or
    /// broadcast.
    pub(crate) fn thread_settings(&self, thread_id: &str) -> Option<ObservedThreadSettings> {
        let projection = self
            .threads
            .lock()
            .expect("codex projections")
            .get(thread_id)
            .cloned()?;
        projection.lock().expect("codex projection").thread_settings()
    }

    /// Clear the cached Thread Settings fact when events may have been dropped;
    /// unknown is safer than presenting a stale mode as current.
    pub(crate) fn clear_thread_settings(&self, thread_id: &str) {
        let projection = self
            .threads
            .lock()
            .expect("codex projections")
            .get(thread_id)
            .cloned();
        if let Some(projection) = projection {
            projection
                .lock()
                .expect("codex projection")
                .forget_thread_settings();
        }
    }

    /// Fold `thread/settings/updated`'s model/provider pair into the ordered
    /// model fact (issue #910). The broadcast carries the thread's `model` and
    /// `modelProvider`, so every subscriber follows a provider/model change
    /// without a read. It is stamped at arrival, so a read that started later
    /// still wins, and one that started earlier cannot resurrect the pair it
    /// saw before the broadcast.
    pub(crate) fn apply_thread_model_settings(&self, thread_id: &str, params: &Value) {
        let Some(settings) = params.get("threadSettings") else {
            return;
        };
        let text = |key: &str| {
            settings
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let (Some(model), Some(provider)) = (text("model"), text("modelProvider")) else {
            return;
        };
        let variant = self.model(thread_id).and_then(|held| held.variant);
        self.observe_thread_model(
            thread_id,
            Some(ModelIdentity {
                provider_id: provider,
                model_id: model,
                variant,
            }),
            self.next_model_stamp(),
        );
    }
}
