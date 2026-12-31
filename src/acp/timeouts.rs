//! Per-client ACP request budgets: short control RPCs, long streaming Turns
//! and the bounded cancel grace a timed-out Turn gets before its session is
//! abandoned.

use std::time::Duration;

use super::transport::DEFAULT_REQUEST_TIMEOUT;

/// How long one `session/prompt` Turn may run before cola marks it failed.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Per-client request budgets: short control RPCs, long streaming Turns, the
/// bounded cancel grace a timed-out Turn gets before its session is abandoned,
/// and the agent authentication budget.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AcpTimeouts {
    pub(crate) request: Duration,
    pub(crate) prompt: Duration,
    pub(crate) cancel_grace: Duration,
    pub(crate) auth: Duration,
}

impl Default for AcpTimeouts {
    fn default() -> Self {
        Self {
            request: DEFAULT_REQUEST_TIMEOUT,
            prompt: PROMPT_TIMEOUT,
            cancel_grace: Duration::from_secs(5),
            auth: Duration::from_secs(5 * 60),
        }
    }
}
