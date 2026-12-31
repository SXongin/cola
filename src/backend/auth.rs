//! Neutral ACP authentication DTOs (ADR-0147, ticket #1598).

/// One authentication method an ACP agent advertised in `initialize`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthMethod {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub kind: AuthMethodKind,
}

/// How an authentication method is completed (ACP `AuthMethod.type`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMethodKind {
    Agent,
    Terminal,
}

/// Why an in-flight authentication cannot be completed remotely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthFallback {
    Loopback,
    Timeout,
}

/// One pending ACP authentication surface.
#[derive(Debug, Clone, PartialEq)]
pub struct AuthRequest {
    pub id: String,
    pub session_id: String,
    pub directory: String,
    pub origin_thread: Option<crate::config::ThreadKey>,
    pub agent: String,
    pub methods: Vec<AuthMethod>,
    pub url: Option<String>,
    pub instructions: Option<String>,
    pub failure: Option<String>,
    pub fallback: Option<AuthFallback>,
    pub retryable: bool,
}
