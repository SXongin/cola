//! Codex Agent Client options by ADR-0142 authority layer (flat TOML keys).

use serde::{Deserialize, Serialize};

use super::{ApprovalPolicy, ReasoningSummary, SandboxMode, ServerStartPolicy};

/// Flat keys a `kind = "codex"` client accepts; `apply_on_adopt` is retired.
pub(super) const CODEX_CLIENT_KEYS: &[&str] = &[
    "start_server",
    "sandbox",
    "approval_policy",
    "reasoning_summary",
    "computer_use",
];

/// The retired key and the contract that replaced it.
pub(super) const RETIRED_APPLY_ON_ADOPT: &str = "apply_on_adopt";
pub(super) const RETIRED_APPLY_ON_ADOPT_REPLACEMENT: &str = "`sandbox`, `approval_policy` and `reasoning_summary` are new-thread defaults sent only on \
     `thread/start` for threads cola creates; cola never sends per-thread overrides on \
     `thread/resume` for an adopted or re-attached thread";

/// Connection/attachment options: whether cola may start the shared daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CodexConnectionOptions {
    /// `auto` (lazy, default), `never` (attach-only), or `eager` (start at boot).
    #[serde(default)]
    pub start_server: ServerStartPolicy,
}

/// New-thread defaults sent on `thread/start` only, never on `thread/resume`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexNewThreadDefaults {
    /// `thread/start`'s `sandbox` (issue #898); `None` sends nothing.
    #[serde(default)]
    pub sandbox: Option<SandboxMode>,
    /// `thread/start`'s `approvalPolicy`; `None` sends nothing.
    #[serde(default)]
    pub approval_policy: Option<ApprovalPolicy>,
    /// `thread/start`'s `config.model_reasoning_summary` (issue #900).
    #[serde(default)]
    pub reasoning_summary: ReasoningSummary,
}

impl Default for CodexNewThreadDefaults {
    fn default() -> Self {
        Self {
            sandbox: None,
            approval_policy: None,
            reasoning_summary: ReasoningSummary::Auto,
        }
    }
}

/// Capability-provisioning options (future keys belong to this layer only).
/// `computer_use` is opt-in and Windows-only in the current scope (issue
/// #1466/#1468); `cola config show` prints it only when the file spells it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CodexCapabilityOptions {
    #[serde(default, deserialize_with = "deserialize_option_bool")]
    pub computer_use: bool,
}

fn deserialize_option_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;

    let value = toml::Value::deserialize(deserializer)?;
    match value {
        toml::Value::Boolean(enabled) => Ok(enabled),
        other => Err(D::Error::custom(format!(
            "`computer_use` must be `true` or `false`, got `{other}`"
        ))),
    }
}

/// A `kind = "codex"` Agent Client's options grouped by authority layer.
///
/// Uses the same [`ServerStartPolicy`] the `opencode` kind reads; Codex's
/// daemon is shared and cola may start it but never owns or reaps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CodexConfig {
    #[serde(flatten)]
    pub connection: CodexConnectionOptions,
    #[serde(flatten)]
    pub new_thread: CodexNewThreadDefaults,
    #[serde(flatten)]
    pub capabilities: CodexCapabilityOptions,
}
