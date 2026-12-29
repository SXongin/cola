//! Failures of the ACP agent process and its JSON-RPC transport.

use thiserror::Error;

/// The ACP protocol version cola speaks and advertises in `initialize`.
pub(crate) const ACP_PROTOCOL_VERSION: u32 = 1;

pub(crate) type Result<T> = std::result::Result<T, AcpError>;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub(crate) enum AcpError {
    /// The configured command could not be started.
    #[error("could not start ACP agent `{command}`: {detail}")]
    Spawn { command: String, detail: String },

    /// The agent answered `initialize` with a protocol version cola does not
    /// speak.
    #[error(
        "ACP agent `{command}` answered protocol version {got}, but cola requires ACP version {expected}"
    )]
    VersionMismatch {
        command: String,
        expected: u32,
        got: u32,
    },

    /// `initialize` failed for a reason other than a protocol mismatch.
    #[error("ACP agent `{command}` failed to initialize (ACP version {version}): {detail}")]
    Initialize {
        command: String,
        version: u32,
        detail: String,
    },

    /// A JSON-RPC request answered with the protocol's `error` member.
    #[error("ACP agent `{command}` `{method}` failed ({code:?}): {detail}")]
    Rpc {
        command: String,
        method: String,
        code: Option<i64>,
        detail: String,
    },

    /// The agent process exited (or closed its stream) before answering.
    #[error("ACP agent `{command}` process exited before answering `{method}`: {detail}")]
    ProcessExited {
        command: String,
        method: String,
        detail: String,
    },

    /// The process was already gone when a request was attempted.
    #[error("ACP agent `{command}` is not running: {detail}")]
    NotRunning { command: String, detail: String },

    /// The live agent withheld its answer past the request budget.
    #[error("ACP agent `{command}` did not answer `{method}` within {millis}ms")]
    Timeout {
        command: String,
        method: String,
        millis: u128,
    },
}

impl AcpError {
    /// The protocol failure that names the configured command and version.
    pub(crate) fn initialize_failure(command: &str, error: AcpError) -> Self {
        match error {
            AcpError::VersionMismatch { .. } => error,
            other => AcpError::Initialize {
                command: command.to_string(),
                version: ACP_PROTOCOL_VERSION,
                detail: other.to_string(),
            },
        }
    }
}
