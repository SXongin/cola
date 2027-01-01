//! ACP `initialize` negotiation, staged client capabilities and parsed agent facts.

use serde_json::{Value, json};

use crate::backend::types::{AgentCapabilities, AuthMethod};
use crate::backend::{ChildAgentMode, PlanMode, QuestionMode, UsageMode};

use crate::acp::attachments::PromptCapabilities;
use crate::acp::auth;
use crate::acp::error::{ACP_PROTOCOL_VERSION, AcpError, Result};
use crate::acp::host::AcpHost;
use crate::acp::session::ObservedConfigCapabilities;
use crate::acp::transport::AcpProcess;

/// How long `initialize` may take before the spawned agent is called wedged.
const INITIALIZE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// How the agent identified itself during `initialize`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AcpAgentInfo {
    pub name: String,
    pub title: Option<String>,
    pub version: String,
}

impl AcpAgentInfo {
    pub(super) fn display_name(&self) -> &str {
        self.title
            .as_deref()
            .filter(|title| !title.is_empty())
            .unwrap_or(&self.name)
    }
}

/// The negotiated initialization facts kept for diagnostics and later slices.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AcpInitialize {
    pub protocol_version: u32,
    pub agent_info: Option<AcpAgentInfo>,
    pub agent_capabilities: Value,
    pub auth_methods: Vec<AuthMethod>,
}

/// The optional Session methods the agent advertised in `initialize`.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct AcpSessionSurfaces {
    pub(super) list: bool,
    pub(super) resume: bool,
    pub(super) close: bool,
    pub(super) delete: bool,
    pub(super) title: bool,
    pub(super) load_session: bool,
    pub(super) options: bool,
}

fn session_capability_advertised(capabilities: &Value, key: &str) -> bool {
    matches!(
        capabilities
            .get("sessionCapabilities")
            .and_then(|caps| caps.get(key)),
        Some(Value::Bool(true)) | Some(Value::Object(_))
    )
}

impl AcpInitialize {
    pub(super) fn agent_label(&self) -> String {
        match &self.agent_info {
            Some(info) => format!("{} {}", info.display_name(), info.version),
            None => "unknown agent".to_string(),
        }
    }

    pub(super) fn auth_status_advertised(&self) -> bool {
        auth::auth_status_advertised(&self.agent_capabilities)
    }

    pub(super) fn prompt_capabilities(&self) -> PromptCapabilities {
        PromptCapabilities::from_agent_capabilities(&self.agent_capabilities)
    }

    pub(super) fn session_surfaces(&self) -> AcpSessionSurfaces {
        AcpSessionSurfaces {
            list: session_capability_advertised(&self.agent_capabilities, "list"),
            resume: session_capability_advertised(&self.agent_capabilities, "resume"),
            close: session_capability_advertised(&self.agent_capabilities, "close"),
            delete: session_capability_advertised(&self.agent_capabilities, "delete"),
            title: session_capability_advertised(&self.agent_capabilities, "title"),
            load_session: self
                .agent_capabilities
                .get("loadSession")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            options: session_capability_advertised(&self.agent_capabilities, "options"),
        }
    }
}

/// The `initialize` request cola sends: v1, its client identity, and only the
/// client capabilities this build actually handles. ACP treats every omitted
/// capability as unsupported; later slices extend this declaration only with
/// their handlers (ADR-0147 decision 4).
pub(crate) fn initialize_params() -> Value {
    json!({
        "protocolVersion": ACP_PROTOCOL_VERSION,
        "clientCapabilities": client_capabilities(),
        "clientInfo": {
            "name": "cola",
            "title": "cola",
            "version": crate::version::release_version(),
        },
    })
}

/// Only what this build handles is advertised; see ADR-0147's ticket updates
/// for the per-ticket capability declaration.
pub(crate) fn client_capabilities() -> Value {
    json!({
        "fs": {
            "readTextFile": true,
            "writeTextFile": true,
        },
        "terminal": true,
        "subagents": {},
        "plan": {},
        "session": {
            "compaction": {},
            "configOptions": { "boolean": {} },
        },
        "elicitation": {
            "form": {},
            "url": {},
        },
        "auth": {},
    })
}

pub(super) fn acp_capabilities(observed: ObservedConfigCapabilities) -> AgentCapabilities {
    AgentCapabilities {
        background_runs: false,
        child_agents: ChildAgentMode::ChildSessions,
        child_evidence: true,
        plan: PlanMode::TurnPlan,
        compaction: true,
        usage: UsageMode::Cumulative,
        questions: QuestionMode::Session,
        modes: false,
        models: observed.models,
        settings: observed.settings,
        diffs: false,
        mcp: false,
    }
}

pub(super) fn parse_initialize(command: &str, value: Value) -> Result<AcpInitialize> {
    let object = value.as_object().ok_or_else(|| AcpError::Initialize {
        command: command.to_string(),
        version: ACP_PROTOCOL_VERSION,
        detail: "initialize result is not a JSON object".to_string(),
    })?;
    let protocol_version = object
        .get("protocolVersion")
        .and_then(Value::as_u64)
        .ok_or_else(|| AcpError::Initialize {
            command: command.to_string(),
            version: ACP_PROTOCOL_VERSION,
            detail: "initialize result carries no numeric protocolVersion".to_string(),
        })?;
    if protocol_version != u64::from(ACP_PROTOCOL_VERSION) {
        return Err(AcpError::VersionMismatch {
            command: command.to_string(),
            expected: ACP_PROTOCOL_VERSION,
            got: protocol_version.min(u32::MAX as u64) as u32,
        });
    }
    let agent_info = match object.get("agentInfo") {
        None | Some(Value::Null) => None,
        Some(value) => Some(parse_agent_info(command, value)?),
    };
    Ok(AcpInitialize {
        protocol_version: ACP_PROTOCOL_VERSION,
        agent_info,
        agent_capabilities: object
            .get("agentCapabilities")
            .cloned()
            .unwrap_or_else(|| json!({})),
        auth_methods: auth::parse_auth_methods(
            object
                .get("authMethods")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
        ),
    })
}

fn parse_agent_info(command: &str, value: &Value) -> Result<AcpAgentInfo> {
    let object = value.as_object().ok_or_else(|| AcpError::Initialize {
        command: command.to_string(),
        version: ACP_PROTOCOL_VERSION,
        detail: "initialize agentInfo is not a JSON object".to_string(),
    })?;
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| AcpError::Initialize {
            command: command.to_string(),
            version: ACP_PROTOCOL_VERSION,
            detail: "initialize agentInfo carries no name".to_string(),
        })?
        .to_string();
    let version = object
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    Ok(AcpAgentInfo {
        name,
        title: object.get("title").and_then(Value::as_str).map(str::to_string),
        version,
    })
}

/// Send `initialize` to a freshly spawned process and bound the wait. A
/// detach during the wait shuts the process down and reports the detach.
pub(super) async fn initialize_exchange(
    command: &str,
    process: &AcpProcess,
    host: &AcpHost,
    detach_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<Value> {
    let params = initialize_params();
    let initialize = process.request("initialize", params);
    tokio::pin!(initialize);
    let initialized = tokio::time::timeout(INITIALIZE_TIMEOUT, &mut initialize);
    tokio::pin!(initialized);
    tokio::select! {
        biased;
        _ = detach_rx.changed() => {
            host.shutdown().await;
            process.shutdown().await;
            Err(AcpError::Initialize {
                command: command.to_string(),
                version: ACP_PROTOCOL_VERSION,
                detail: "client detached while initializing".to_string(),
            })
        }
        result = &mut initialized => match result {
            Err(_) => {
                host.shutdown().await;
                process.shutdown().await;
                Err(AcpError::Initialize {
                    command: command.to_string(),
                    version: ACP_PROTOCOL_VERSION,
                    detail: format!("initialize did not answer within {INITIALIZE_TIMEOUT:?}"),
                })
            }
            Ok(Err(error)) => {
                host.shutdown().await;
                process.shutdown().await;
                Err(AcpError::initialize_failure(command, error))
            }
            Ok(Ok(response)) => Ok(response),
        },
    }
}
