use thiserror::Error;

#[derive(Debug, Error)]
#[allow(dead_code)] // variants reachable as subsystems expand
pub enum BridgeError {
    #[error("opencode error: {0}")]
    OpenCode(String),

    /// A failure of the active agent client's own runtime, in the neutral
    /// vocabulary the seam needs (spec #860, ADR-0090): a second adapter
    /// reports through here rather than borrowing the first adapter's variant.
    /// `client` is the adapter kind's label, so the display keeps the shape the
    /// OpenCode arm has ("codex error: …").
    #[error("{client} error: {detail}")]
    Client { client: &'static str, detail: String },

    #[error("feishu error: {0}")]
    Feishu(String),

    /// A Feishu REST call refused with a non-success HTTP status, the status
    /// typed so a failed card write can tell a recoverable 5xx/429/408 from a
    /// permanent 4xx (ADR-0067's Pending Card Update classification). The
    /// display text matches the `Feishu` variant's, so log lines and messages
    /// do not change shape.
    #[error("feishu error: {detail}")]
    FeishuHttp { status: u16, detail: String },

    /// A Feishu response body this build could not decode. The request may
    /// still have been **applied** — a 2xx whose body is malformed says nothing
    /// about the write — so a caller must read it as ambiguous, never as proof
    /// that nothing was written (issue #1103).
    #[error("feishu response parse error: {0}")]
    FeishuParse(String),

    /// Feishu refused a message write with its **frequency limit** — the
    /// per-message update window, reported as a business code inside the
    /// response body (`230020` "Update the single messages too frequently",
    /// `230429`, and the app-level `99991400`), on a 200 or a 400 alike.
    ///
    /// Typed apart from [`Self::Feishu`] because nothing was written and the
    /// same body succeeds once the window passes: a caller can retry it, and a
    /// log line must not call it a permanent refusal (issue #1103). It is
    /// deliberately **not** [`Self::is_recoverable_card_write`]: that predicate
    /// answers "the delivery layer still owes this write a retry", and a direct
    /// card PATCH is not queued on its own — the bridge retries a live block's
    /// arrival itself, and only a terminal body's writer may claim the payload
    /// as owed (ADR-0115, issue #1201).
    #[error("feishu rate limited ({code}): {detail}")]
    FeishuRateLimited { code: i64, detail: String },

    /// Feishu rejected the CARD CONTENT itself (HTTP 400 `code: 230099`,
    /// "Failed to create card content"): the platform's parser or a card limit
    /// refused the JSON, so re-sending the same content never succeeds. The
    /// render layer degrades the card (fenced markdown) instead of retrying it
    /// verbatim, which would leave the turn's card frozen forever.
    #[error("card content rejected ({code}): {detail}")]
    CardContentRejected { code: i64, detail: String },

    #[error("session not found: {0}")]
    SessionNotFound(String),

    /// A mapped Session could not be restored after a restart or runtime
    /// respawn, and the client will not pretend it survived: the remedy is a
    /// fresh `/new` Session.
    #[error("session `{session_id}` was lost: {detail}; use `/new` to start a fresh session")]
    SessionLost { session_id: String, detail: String },

    /// The addressed request/resource no longer exists on the backend (a
    /// request-reply endpoint returned 404). Distinct from `SessionNotFound`:
    /// this is the benign "already resolved elsewhere" case, not a stale
    /// session mapping.
    #[error("not found: {0}")]
    NotFound(String),

    /// A durable state file this build cannot safely interpret — today only a
    /// format version newer than this build writes (ADR-0091). Refusing is
    /// deliberate: reading it as version 0 and rewriting would destroy a newer
    /// process's state.
    #[error("state error: {0}")]
    State(String),

    /// A Pending Session declaration was refused because a restart or Client
    /// switch holds the shared claim and is clearing Pending Sessions
    /// (ADR-0128, ADR-0145). Nothing was persisted.
    #[error("pending session declaration refused while a restart or switch is in progress")]
    PendingFrozen,

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("url parse error: {0}")]
    Url(#[from] url::ParseError),
}

pub type Result<T> = std::result::Result<T, BridgeError>;

impl BridgeError {
    /// True when the OpenCode server reported the session does not exist
    /// (404, or the dedicated SessionNotFound variant). cola recreates the
    /// session and retries once in that case — this happens when the mapped
    /// session lives in a different (old) store after a store/server switch.
    pub fn is_session_not_found(&self) -> bool {
        match self {
            BridgeError::SessionNotFound(_) => true,
            BridgeError::Http(e) => e.status() == Some(reqwest::StatusCode::NOT_FOUND),
            _ => false,
        }
    }

    /// True when the backend reported the addressed request/resource no longer
    /// exists — a 404, or the dedicated `NotFound` variant a request-reply
    /// endpoint maps one to. A resolved-elsewhere permission/question is a
    /// benign outcome, not a failure.
    pub fn is_not_found(&self) -> bool {
        match self {
            BridgeError::NotFound(_) => true,
            BridgeError::Http(e) => e.status() == Some(reqwest::StatusCode::NOT_FOUND),
            _ => false,
        }
    }

    /// True when a failed card/message write proves the addressed **message is
    /// gone** (deleted): nothing can be clicked on a message that no longer
    /// exists, so a caller neutralizing it may stop instead of retrying forever.
    ///
    /// Only the platform's **specific** message-missing response qualifies:
    /// Feishu reports it inside a 2xx body as API code `230002`
    /// ([`BridgeError::Feishu`]'s `update error 230002: message not found`), so
    /// this is a detail check. A bare HTTP 404 — a proxy, an endpoint outage, a
    /// transient routing miss — can leave the message intact, so it stays
    /// **retryable**; discarding the withdrawal state on it would strand a
    /// card whose controls are still live.
    pub(crate) fn is_message_gone(&self) -> bool {
        match self {
            BridgeError::Feishu(detail) => {
                let detail = detail.to_ascii_lowercase();
                detail.contains("230002")
                    || detail.contains("message not found")
                    || detail.contains("消息不存在")
            }
            _ => false,
        }
    }

    /// Whether Feishu refused the write with its per-message **frequency
    /// limit** (issue #1103): nothing was written, and the identical body
    /// succeeds later, so the refusal proves a retry is both safe (no
    /// unsubmitted text was replaced) and worthwhile.
    pub(crate) fn is_rate_limited(&self) -> bool {
        matches!(self, BridgeError::FeishuRateLimited { .. })
    }

    /// Whether this refusal is the restart/switch Pending Session freeze: the
    /// caller refuses the user without claiming a pending was persisted.
    pub(crate) fn is_pending_frozen(&self) -> bool {
        matches!(self, Self::PendingFrozen)
    }

    /// Whether a failed card write may succeed on a retry (ADR-0067): transport
    /// errors, timeouts, 5xx, 429 and 408 are recoverable; a content rejection
    /// or any other refusal is permanent. `Feishu(String)` covers API-level
    /// errors reported inside a 2xx body — a semantic refusal, never retried.
    ///
    /// A rate limit is retryable in principle but answers **false** here: this
    /// predicate means "the delivery layer still owes the write", and the call
    /// sites that ask are queued writes plus the flush's own accounting. A
    /// direct card PATCH is not queued on its own, so reading the limit as owed
    /// would claim a retry nobody holds; the bridge retries a live block's
    /// arrival itself ([`Self::is_rate_limited`], issue #1103), and the ending's
    /// flush claims a terminal body explicitly
    /// ([`crate::feishu::delivery::DeliveryObserver::owe_rate_limited_write`],
    /// ADR-0115).
    pub(crate) fn is_recoverable_card_write(&self) -> bool {
        match self {
            BridgeError::Http(_) | BridgeError::Io(_) => true,
            BridgeError::FeishuHttp { status, .. } => *status >= 500 || *status == 429 || *status == 408,
            _ => false,
        }
    }

    /// Whether a failed **create** proves the platform created no message
    /// (spec #561, review #569): a card-content rejection, or an explicit 4xx
    /// refusal other than the ambiguous 408, was refused before any message
    /// existed — a retry cannot duplicate it, so a projection's create stays
    /// retryable. Transport errors, timeouts, 5xx and untyped API errors may
    /// have landed, so they are treated as single-shot. This axis is
    /// deliberately NOT [`Self::is_recoverable_card_write`] (ADR-0067's
    /// vocabulary, reused for creates): a 4xx is permanent there but
    /// definitely-not-delivered here, and a 5xx is recoverable there but
    /// ambiguous here.
    pub(crate) fn is_definite_non_delivery(&self) -> bool {
        match self {
            BridgeError::CardContentRejected { .. } => true,
            BridgeError::FeishuHttp { status, .. } => (400..500).contains(status) && *status != 408,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The frequency limit is its own refusal (issue #1103): nothing was
    /// written, so a caller may retry the identical body — but it is not a
    /// queued delivery the delivery layer owes, and it is not a content
    /// rejection, so reading it as either would misreport the card.
    #[test]
    fn the_frequency_limit_is_its_own_retryable_refusal() {
        let rate = BridgeError::FeishuRateLimited {
            code: 230429,
            detail: "update error 230429: This operation triggers the frequency limit.".into(),
        };
        assert!(rate.is_rate_limited());
        assert!(
            !rate.is_recoverable_card_write(),
            "no queued write holds the retry"
        );
        assert!(
            !rate.is_message_gone(),
            "a rate limit says nothing about the message being deleted, so it is not a gone message"
        );
        assert!(
            !BridgeError::Feishu("update error 230002: message not found".into()).is_rate_limited(),
            "a gone message is the sibling refusal, so it is not a rate limit"
        );
        assert!(
            !BridgeError::CardContentRejected {
                code: 230099,
                detail: "refused".into(),
            }
            .is_rate_limited(),
            "a content rejection is deterministic, so it is not a rate limit"
        );
    }

    /// Only the platform's specific message-missing response is terminal: a
    /// bare 404 or a NotFound can come from a proxy or an endpoint outage and
    /// leave the message (and its clickable controls) intact.
    #[test]
    fn message_gone_is_the_specific_missing_message_response_only() {
        assert!(BridgeError::Feishu("update error 230002: message not found".into()).is_message_gone());
        assert!(BridgeError::Feishu("message not found".into()).is_message_gone());
        assert!(BridgeError::Feishu("update error 230002: 消息不存在".into()).is_message_gone());
        assert!(!BridgeError::Feishu("update error 230020: rate limit".into()).is_message_gone());
        assert!(
            !BridgeError::FeishuHttp {
                status: 404,
                detail: "proxy miss".into()
            }
            .is_message_gone(),
            "a bare 404 leaves the retry state alone"
        );
        assert!(!BridgeError::NotFound("message om_1".into()).is_message_gone());
        assert!(!BridgeError::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, "x")).is_message_gone());
    }

    /// ADR-0067's retry rule: transport, timeouts, 5xx and rate limits recover;
    /// a refused content or any other refusal is permanent.
    #[test]
    fn card_write_recoverability_follows_the_retry_rule() {
        assert!(BridgeError::Io(std::io::Error::other("connection reset")).is_recoverable_card_write());

        for status in [500u16, 502, 503, 429, 408] {
            assert!(
                BridgeError::FeishuHttp {
                    status,
                    detail: String::new()
                }
                .is_recoverable_card_write(),
                "{status} must be retryable"
            );
        }
        for status in [400u16, 401, 403, 404, 422] {
            assert!(
                !BridgeError::FeishuHttp {
                    status,
                    detail: String::new()
                }
                .is_recoverable_card_write(),
                "{status} must be permanent"
            );
        }

        assert!(
            !BridgeError::CardContentRejected {
                code: 230099,
                detail: String::new()
            }
            .is_recoverable_card_write()
        );
        assert!(
            !BridgeError::Feishu("update error 230002: message not found".into()).is_recoverable_card_write()
        );
    }

    /// A create's definite non-delivery (spec #561, review #569): a content
    /// rejection and an explicit 4xx refusal (except the ambiguous 408) prove
    /// no message was created; transport errors, 5xx and untyped API errors
    /// may have landed.
    #[test]
    fn create_non_delivery_classification_splits_retryable_from_ambiguous() {
        assert!(
            BridgeError::CardContentRejected {
                code: 230099,
                detail: String::new()
            }
            .is_definite_non_delivery()
        );
        for status in [400u16, 401, 403, 404, 422, 429] {
            assert!(
                BridgeError::FeishuHttp {
                    status,
                    detail: String::new()
                }
                .is_definite_non_delivery(),
                "{status} proves no message was created"
            );
        }
        for status in [408u16, 500, 502, 503] {
            assert!(
                !BridgeError::FeishuHttp {
                    status,
                    detail: String::new()
                }
                .is_definite_non_delivery(),
                "{status} is ambiguous: the message may have landed"
            );
        }
        assert!(!BridgeError::Io(std::io::Error::other("reset")).is_definite_non_delivery());
        assert!(!BridgeError::Feishu("semantic refusal".into()).is_definite_non_delivery());
    }
}
