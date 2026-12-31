//! The request wait, split at three seams (spec #298, ticket C): the
//! request-kind adapters, the request-flow engine, and the card-delivery
//! helpers.
//!
//! - `kind` — `PendingRequest` and the `RequestKind` adapters
//!   (`PermissionKind`, `QuestionKind`): the endpoint, card content, state and
//!   click semantics a request kind owns. A third wait costs one adapter
//!   there, not a tour of the module.
//! - `permission_click` / `question_click` — the two kinds' click handlers: the
//!   decision path behind `RequestKind::handle_action`, split from its trait
//!   surface so each file stays within the size and function budgets.
//! - `flow` — `RequestFlow`: the poll sweep (poll → prepare → render →
//!   resolve), the in-flight state, and the double-click and claim guards. The
//!   kind seam is its only per-kind dependency.
//! - `delivery` — the card-delivery helpers: `resolve_blocks` (the one
//!   resolution seam), the callback-ack settling, and the neutral receipt
//!   vocabulary.
//! - `companion` — the over-budget permission companion lane (ADR-0083 §5):
//!   Rich Text → File delivery, its 30 KB sizing, caption and persisted marker.
//!
//! Callers name the owning module (`request::flow::…`, `request::kind::…`,
//! `request::delivery::…`); the submodules are the API, not a re-export shim.

pub(crate) mod auth;
pub(crate) mod companion;
pub(crate) mod delivery;
pub(crate) mod flow;
pub(crate) mod kind;
pub(crate) mod permission_click;
pub(crate) mod question_click;
mod recovery;
