use crate::config::FeishuConfig;
use serde::Deserialize;

/// The Feishu open platform host used in production.
const DEFAULT_BASE_URL: &str = "https://open.feishu.cn";

/// The scope [`Client::set_instant_reminder`] needs. Re-exported from the
/// permission manifest so the bridge and setup/doctor share one spelling.
pub(crate) use crate::feishu::manifest::INSTANT_REMINDER_SCOPE;

/// The scope [`Client::pin_message`] / [`Client::unpin_message`] need, named
/// for the same reason.
pub(crate) const MESSAGE_PIN_SCOPE: &str = "im:message.pins:write_only";

// Verified in Feishu's Edit message error table:
// https://open.feishu.cn/document/server-docs/im-v1/message/update
// 230072 is the per-message edit-count ceiling (20 edits). 230020 is a
// frequency limit and must not trigger a fresh-copy fallback.
const MESSAGE_EDIT_LIMIT_REACHED_CODE: i32 = 230072;

/// The per-message **frequency limit** business codes (issue #1103). Feishu
/// reports them inside the response body rather than the status line: `230020`
/// "This operation triggers the frequency limit" (the update window, in the
/// Edit message error table above), `230429` ("This operation triggers the
/// frequency limit", the same refusal under its documented umbrella code), and
/// `99991400` (the app-level "request trigger frequency limit" — the same
/// refusal one layer up, issue #1201). A limit can ride a 200, a 400, or
/// another refusal status such as a 429. Nothing is written, so the identical
/// body succeeds once the window passes — typed so a caller retries instead of
/// calling it permanent.
const RATE_LIMIT_CODES: [i32; 3] = [230020, 230429, 99991400];

/// A minimal Feishu REST client.
pub struct Client {
    http: reqwest::Client,
    /// Scheme + host every REST call is built on. Production uses the Feishu
    /// open platform; wire tests point it at a local fake server (ADR-0031).
    base_url: String,
    app_id: String,
    app_secret: String,
    access_token: std::sync::Mutex<Option<CachedToken>>,
}

/// A UTF-8-safe prefix of `text` for diagnostics: byte slicing would panic
/// when the limit lands inside a multi-byte character.
fn body_snippet(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// Classify one response body, surfacing the HTTP status and a body snippet on
/// any failure. Feishu (or an intermediary proxy) can answer with non-JSON
/// bodies — HTML error pages, block pages — and a bare decode error ("error
/// decoding response body") hides that; the diagnostic makes the actual cause
/// visible in the logs.
///
/// Split from [`read_body_with_diag`] so the authorized send path can inspect a
/// body for a rejected tenant token before it becomes an error (issue #1133).
fn classify_body(status: reqwest::StatusCode, text: String, what: &str) -> crate::error::Result<String> {
    if !status.is_success() {
        // A card-content rejection arrives as HTTP 400 with `code: 230099` in
        // the body; type it so render callers can degrade instead of retrying
        // the same JSON forever.
        if let Some(code) = rejection_code(&text) {
            return Err(crate::error::BridgeError::CardContentRejected {
                code,
                detail: format!("{what} HTTP {status}: {}", body_snippet(&text, 200)),
            });
        }
        // The frequency limit arrives the same way (HTTP 400, business code in
        // the body): nothing was written, so type it as retryable rather than
        // letting it read as a permanent refusal (issue #1103).
        if let Some(code) = rate_limit_code(&text) {
            return Err(crate::error::BridgeError::FeishuRateLimited {
                code,
                detail: format!("{what} HTTP {status}: {}", body_snippet(&text, 200)),
            });
        }
        return Err(crate::error::BridgeError::FeishuHttp {
            status: status.as_u16(),
            detail: format!("{what} HTTP {status}: {}", body_snippet(&text, 200)),
        });
    }
    Ok(text)
}

async fn read_body_with_diag(resp: reqwest::Response, what: &str) -> crate::error::Result<String> {
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    classify_body(status, text, what)
}

/// The `230099` "Failed to create card content" umbrella: the platform refused
/// the card JSON itself (markdown parse error, table count/row limits, element
/// counts). Deterministic — the same content is rejected on every retry.
fn is_card_content_rejection(code: i64) -> bool {
    code == 230099
}

/// The response body's business code, when it carries one.
fn body_code(body: &str) -> Option<i64> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    v.get("code")?.as_i64()
}

/// `Some(code)` when a response body is a card-content rejection.
fn rejection_code(body: &str) -> Option<i64> {
    body_code(body).filter(|code| is_card_content_rejection(*code))
}

/// Whether `code` is the per-message frequency limit (see
/// [`RATE_LIMIT_CODES`]).
fn is_rate_limit_code(code: i64) -> bool {
    RATE_LIMIT_CODES.iter().any(|limit| i64::from(*limit) == code)
}

/// The body's business code, when that code is the frequency limit: the limit
/// arrives inside the response, so a status check alone cannot see it.
fn rate_limit_code(body: &str) -> Option<i64> {
    body_code(body).filter(|code| is_rate_limit_code(*code))
}

/// The **tenant-token-invalid** business codes a business call can carry. The
/// platform rejected the access credential itself, so the request was never
/// processed and may be retried after a refetch (issue #1133).
///
/// `99991663` is the observed "token expired or invalid" code, and the one
/// Feishu's troubleshooting page names for a rejected tenant token; `20013` is
/// the generic error table's tenant-specific spelling ("The tenant access token
/// passed is invalid"). `99991668` is deliberately absent: it names a **user**
/// access token, which a tenant-token refetch cannot fix.
const TOKEN_INVALID_CODES: [i64; 2] = [99991663, 20013];

/// Whether `code` names a rejected tenant access token (see
/// [`TOKEN_INVALID_CODES`]).
fn is_token_invalid_code(code: i64) -> bool {
    TOKEN_INVALID_CODES.contains(&code)
}

/// `Some(code)` when a response body rejects the tenant access token.
fn rejected_token_code(body: &str) -> Option<i64> {
    body_code(body).filter(|code| is_token_invalid_code(*code))
}

/// Build the error for a non-zero Feishu API `code`, typing card-content
/// rejections so render callers can recognize them, and the frequency limit so
/// a caller can retry it instead of treating it as permanent (issue #1103).
fn api_error(prefix: &str, code: i64, msg: &str) -> crate::error::BridgeError {
    if is_card_content_rejection(code) {
        crate::error::BridgeError::CardContentRejected {
            code,
            detail: format!("{prefix}: {msg}"),
        }
    } else if is_rate_limit_code(code) {
        crate::error::BridgeError::FeishuRateLimited {
            code,
            detail: format!("{prefix}: {msg}"),
        }
    } else {
        crate::error::BridgeError::Feishu(format!("{prefix}: {msg}"))
    }
}

/// The edit endpoint's verdict for a non-zero business code (ADR-0083 §9,
/// issue #1205): the per-message edit budget needs a fresh copy, the frequency
/// limit is retryable in place, and everything else is a plain refusal.
fn edit_refusal_outcome(code: i64) -> crate::feishu::MessageEditOutcome {
    if code == i64::from(MESSAGE_EDIT_LIMIT_REACHED_CODE) {
        crate::feishu::MessageEditOutcome::EditLimitReached
    } else if is_rate_limit_code(code) {
        crate::feishu::MessageEditOutcome::RateLimited
    } else {
        crate::feishu::MessageEditOutcome::Refused
    }
}

/// Decode a JSON body, surfacing a snippet when it isn't JSON instead of the
/// bare reqwest decode error. The HTTP-status half lives in
/// [`read_body_with_diag`]; every public method pairs the two so a 5xx with a
/// success-shaped body can never read as success.
fn parse_json<T: serde::de::DeserializeOwned>(text: &str, what: &str) -> crate::error::Result<T> {
    serde_json::from_str(text).map_err(|e| {
        // Its own variant: a body we could not read may belong to a request that
        // WAS applied, so it must never be read as a refusal (issue #1103).
        crate::error::BridgeError::FeishuParse(format!(
            "parse {what}: {e} — body: {}",
            body_snippet(text, 200)
        ))
    })
}

struct CachedToken {
    token: String,
    /// Monotonic so an NTP correction or a manual clock change cannot make a
    /// live token look expired (or an expired one live).
    expires_at: std::time::Instant,
}

/// A read-back transport failure, typing a request timeout so doctor can name
/// it instead of reading as a generic network error.
fn readback_error(error: crate::error::BridgeError) -> crate::feishu::readback::ApiReadError {
    let timed_out = matches!(
        &error,
        crate::error::BridgeError::Http(source) if source.is_timeout()
    );
    if timed_out {
        crate::feishu::readback::ApiReadError::Timeout(error.to_string())
    } else {
        crate::feishu::readback::ApiReadError::Transport(error.to_string())
    }
}

/// One response read in full by [`Client::send_with_token_raw`]: the status and
/// headers a caller must inspect, plus the body bytes it owns.
struct RawResponse {
    status: reqwest::StatusCode,
    headers: reqwest::header::HeaderMap,
    body: Vec<u8>,
}

/// What a raw response's body is, for the token-invalid scan. A text endpoint is
/// always inspected — the platform's `{"code":…}` envelope is the body, whatever
/// content type it declares — while a binary success is never decoded, so a
/// downloaded image whose bytes happen to spell a token error stays data (issue
/// #1133).
#[derive(Clone, Copy, PartialEq, Eq)]
enum BodyKind {
    Text,
    Binary,
}

/// The rejected-token code a raw response carries, when this body kind is worth
/// inspecting.
fn rejected_token(response: &RawResponse, kind: BodyKind) -> Option<i64> {
    let inspect = match kind {
        BodyKind::Text => true,
        BodyKind::Binary => !response.status.is_success(),
    };
    inspect
        .then(|| rejected_token_code(&String::from_utf8_lossy(&response.body)))
        .flatten()
}

/// Read one response in full, keeping the status and headers a raw caller needs
/// after the body is consumed.
///
/// A body-read failure is [`crate::error::BridgeError::FeishuParse`], never a
/// transport error: the status already arrived, so the request may have been
/// applied and a recoverable classification would invite a duplicate write
/// (issue #1133).
async fn read_raw_response(response: reqwest::Response, what: &str) -> crate::error::Result<RawResponse> {
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .bytes()
        .await
        .map_err(|error| crate::error::BridgeError::FeishuParse(format!("read {what} body: {error}")))?
        .to_vec();
    Ok(RawResponse {
        status,
        headers,
        body,
    })
}

impl Client {
    pub fn new(cfg: FeishuConfig) -> Self {
        Self::with_base_url(cfg, DEFAULT_BASE_URL)
    }

    /// Build a client against an alternate Feishu-compatible base URL. Normal
    /// production code uses [`Client::new`]; wire tests point this at a local
    /// fake server so the HTTP layer itself is exercised end to end (ADR-0031).
    /// A trailing slash is tolerated.
    pub fn with_base_url(cfg: FeishuConfig, base_url: impl Into<String>) -> Self {
        Self {
            http: reqwest::Client::new(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            app_id: cfg.app_id,
            app_secret: cfg.app_secret,
            access_token: std::sync::Mutex::new(None),
        }
    }

    /// Test-only: the production client pointed at a local fake server, with
    /// env proxies disabled (ticket 09) so wire and transport tests behave the
    /// same in a proxied shell as in CI. Production clients keep honoring env
    /// proxies (ADR-0031).
    #[cfg(test)]
    pub(crate) fn for_test_server(cfg: FeishuConfig, base_url: impl Into<String>) -> Self {
        let mut client = Self::with_base_url(cfg, base_url);
        client.http = crate::test_http::no_proxy_transport();
        client
    }

    /// Build a full endpoint URL from an absolute path beginning with `/`.
    fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    /// Obtain a tenant access token, caching it until expiry.
    ///
    /// Business calls go through [`Self::send_with_token`] /
    /// [`Self::send_with_token_raw`], which refetch this token when the platform
    /// rejects it. A caller that reads the cache directly cannot recover from an
    /// early revocation (issue #1133).
    pub async fn get_access_token(&self) -> crate::error::Result<String> {
        {
            let cached = self.access_token.lock().unwrap();
            if let Some(ref token) = *cached
                && token.expires_at > std::time::Instant::now()
            {
                return Ok(token.token.clone());
            }
        }

        let body = serde_json::json!({
            "app_id": self.app_id,
            "app_secret": self.app_secret,
        });

        let text = read_body_with_diag(
            self.http
                .post(self.endpoint("/open-apis/auth/v3/tenant_access_token/internal"))
                .json(&body)
                // Bound the token fetch like the client's other calls (ADR-0076
                // review, B2): the upload/send timeouts start only AFTER this
                // returns, and the client has no overall timeout, so a stalled
                // token endpoint would otherwise block the whole upload/send
                // path indefinitely.
                .timeout(std::time::Duration::from_secs(10))
                .send()
                .await?,
            "token",
        )
        .await?;
        let resp: TokenResponse = parse_json(&text, "token response")?;

        if resp.code != 0 {
            return Err(crate::error::BridgeError::Feishu(format!(
                "token error {}: {}",
                resp.code, resp.msg
            )));
        }

        let token = resp.tenant_access_token.clone();
        // Refresh a minute before Feishu's own expiry; an `expire` at or below
        // 60 seconds (including a negative one) means no cache lifetime, so the
        // next call refetches. Clamp before the cast: a negative `i64` would
        // wrap to a huge `u64` and panic on the `Instant` addition.
        let lifetime = resp.expire.saturating_sub(60).max(0) as u64;
        let expires_at = std::time::Instant::now() + std::time::Duration::from_secs(lifetime);

        let mut cached = self.access_token.lock().unwrap();
        *cached = Some(CachedToken {
            token: token.clone(),
            expires_at,
        });

        Ok(token)
    }

    /// Drop the cached token **only if it is still the one the caller used**: a
    /// concurrent request may already have refetched a fresh token, and
    /// clearing that one would throw away a working credential (issue #1133).
    fn invalidate_access_token(&self, used: &str) {
        let mut cached = self.access_token.lock().unwrap();
        if cached.as_ref().is_some_and(|token| token.token == used) {
            *cached = None;
        }
    }

    /// Send one authorized request, refetching the tenant token and retrying the
    /// SAME request **exactly once** when the platform rejects the cached token
    /// (issue #1133). A token rejection is an authorization failure — the
    /// request was never applied — so retrying a POST cannot duplicate it.
    ///
    /// The retry lives in [`Self::send_with_token_raw`] so both shapes share one
    /// implementation; this one only classifies the final body.
    async fn send_with_token<F>(&self, build: F, what: &str) -> crate::error::Result<String>
    where
        F: Fn(&str) -> reqwest::RequestBuilder,
    {
        let raw = self.send_with_token_raw(build, what, BodyKind::Text).await?;
        classify_body(raw.status, String::from_utf8_lossy(&raw.body).into_owned(), what)
    }

    /// [`Self::send_with_token`] for a caller that must read the status and body
    /// itself (binary downloads, `edit_message`'s 400 contract). `kind` decides
    /// whether a successful body is scanned for a token code.
    async fn send_with_token_raw<F>(
        &self,
        build: F,
        what: &str,
        kind: BodyKind,
    ) -> crate::error::Result<RawResponse>
    where
        F: Fn(&str) -> reqwest::RequestBuilder,
    {
        let token = self.get_access_token().await?;
        let first = read_raw_response(build(&token).send().await?, what).await?;
        if let Some(code) = rejected_token(&first, kind) {
            tracing::warn!(
                "{what}: tenant access token rejected (code {code}); refetching and retrying once"
            );
            self.invalidate_access_token(&token);
            let refreshed = self.get_access_token().await?;
            let retried = read_raw_response(build(&refreshed).send().await?, what).await?;
            if rejected_token(&retried, kind).is_some() {
                // Do not leave a credential the platform just refused cached, so
                // the next call refetches instead of replaying it.
                self.invalidate_access_token(&refreshed);
            }
            return Ok(retried);
        }
        Ok(first)
    }

    /// Reply to a Feishu message with an interactive card.
    pub async fn reply_card(
        &self,
        message_id: &str,
        card: &serde_json::Value,
    ) -> crate::error::Result<String> {
        self.reply_card_with_uuid_opt(message_id, card, None).await
    }

    /// Reply with a card under Feishu's message-dedupe `uuid` (≤50 chars).
    pub async fn reply_card_with_uuid(
        &self,
        message_id: &str,
        card: &serde_json::Value,
        uuid: &str,
    ) -> crate::error::Result<String> {
        self.reply_card_with_uuid_opt(message_id, card, Some(uuid)).await
    }

    async fn reply_card_with_uuid_opt(
        &self,
        message_id: &str,
        card: &serde_json::Value,
        uuid: Option<&str>,
    ) -> crate::error::Result<String> {
        let mut body = serde_json::json!({
            "msg_type": "interactive",
            "content": card.to_string()
        });
        if let Some(uuid) = uuid {
            body["uuid"] = serde_json::json!(uuid);
        }

        let text = self
            .send_with_token(
                |token| {
                    self.http
                        .post(self.endpoint(&format!("/open-apis/im/v1/messages/{message_id}/reply")))
                        .bearer_auth(token)
                        .json(&body)
                },
                "reply card",
            )
            .await?;
        let resp: MessageResponse = parse_json(&text, "reply card response")?;

        if resp.code != 0 {
            Err(api_error(
                &format!("reply card error {}", resp.code),
                i64::from(resp.code),
                &resp.msg,
            ))
        } else {
            Ok(resp.data.message_id)
        }
    }

    /// Get the WebSocket endpoint URL for long-connection mode.
    pub async fn get_ws_endpoint(&self) -> crate::error::Result<String> {
        let body = serde_json::json!({
            "AppID": self.app_id,
            "AppSecret": self.app_secret,
        });

        let resp = self
            .http
            .post(self.endpoint("/callback/ws/endpoint"))
            .json(&body)
            .send()
            .await?;

        let text = read_body_with_diag(resp, "ws endpoint").await?;
        tracing::debug!("WS endpoint response: body={}", body_snippet(&text, 500));

        let resp_data: WsEndpointResponse = parse_json(&text, "ws endpoint")?;

        if resp_data.code != 0 {
            Err(crate::error::BridgeError::Feishu(format!(
                "ws endpoint error {}: {}",
                resp_data.code, resp_data.msg
            )))
        } else {
            Ok(resp_data.data.url)
        }
    }

    /// The bot's own open_id, used to recognise @mentions of cola itself.
    /// Fetches it from the bot info API on each call; the caller caches the
    /// result on `App.bot_open_id` at startup.
    pub async fn bot_open_id(&self) -> crate::error::Result<String> {
        let text = self
            .send_with_token(
                |token| {
                    self.http
                        .get(self.endpoint("/open-apis/bot/v3/info"))
                        .bearer_auth(token)
                },
                "bot info",
            )
            .await?;
        tracing::debug!("bot info response: body={}", body_snippet(&text, 500));

        let parsed: serde_json::Value = parse_json(&text, "bot info")?;
        let code = parsed["code"].as_i64().unwrap_or(-1);
        if code != 0 {
            return Err(crate::error::BridgeError::Feishu(format!(
                "bot info error {code} — body: {text}"
            )));
        }
        parsed["bot"]["open_id"]
            .as_str()
            .map(|s| s.to_string())
            .ok_or_else(|| {
                crate::error::BridgeError::Feishu(format!("bot info missing bot.open_id — body: {text}"))
            })
    }

    async fn get_application_json(
        &self,
        path: &str,
        what: &str,
    ) -> Result<serde_json::Value, crate::feishu::readback::ApiReadError> {
        let raw = self
            .send_with_token_raw(
                |token| {
                    self.http
                        .get(self.endpoint(path))
                        .bearer_auth(token)
                        .timeout(crate::feishu::readback::READBACK_TIMEOUT)
                },
                what,
                BodyKind::Text,
            )
            .await
            .map_err(readback_error)?;
        let body = String::from_utf8_lossy(&raw.body);
        crate::feishu::readback::parse_api_response(raw.status.as_u16(), &body, what)
    }

    /// Read the app's configured scopes and callbacks plus its version ids.
    pub(crate) async fn app_info(
        &self,
        app_id: &str,
    ) -> Result<crate::feishu::readback::AppInfo, crate::feishu::readback::ApiReadError> {
        let path = format!("/open-apis/application/v6/applications/{app_id}?lang=zh_cn");
        let value = self.get_application_json(&path, "app info").await?;
        crate::feishu::readback::AppInfo::from_response(&value)
            .map_err(crate::feishu::readback::ApiReadError::Parse)
    }

    /// Read one app version's publish status and subscribed events.
    pub(crate) async fn app_version_info(
        &self,
        app_id: &str,
        version_id: &str,
    ) -> Result<crate::feishu::readback::AppVersionInfo, crate::feishu::readback::ApiReadError> {
        let path =
            format!("/open-apis/application/v6/applications/{app_id}/app_versions/{version_id}?lang=zh_cn");
        let value = self.get_application_json(&path, "app version info").await?;
        crate::feishu::readback::AppVersionInfo::from_response(&value)
            .map_err(crate::feishu::readback::ApiReadError::Parse)
    }

    /// Read the tenant's grant status for every scope the app requires.
    pub(crate) async fn tenant_scope_grants(
        &self,
    ) -> Result<Vec<crate::feishu::readback::ScopeGrant>, crate::feishu::readback::ApiReadError> {
        let value = self
            .get_application_json("/open-apis/application/v6/scopes", "tenant scope grants")
            .await?;
        crate::feishu::readback::ScopeGrant::list_from_response(&value)
            .map_err(crate::feishu::readback::ApiReadError::Parse)
    }

    /// Send an interactive card to a user (by open_id) or chat.
    pub async fn send_card(
        &self,
        receive_id_type: &str,
        receive_id: &str,
        card: &serde_json::Value,
    ) -> crate::error::Result<String> {
        self.send_card_with_uuid_opt(receive_id_type, receive_id, card, None)
            .await
    }

    /// Send a card under Feishu's message-dedupe `uuid` (≤50 chars).
    pub async fn send_card_with_uuid(
        &self,
        receive_id_type: &str,
        receive_id: &str,
        card: &serde_json::Value,
        uuid: &str,
    ) -> crate::error::Result<String> {
        self.send_card_with_uuid_opt(receive_id_type, receive_id, card, Some(uuid))
            .await
    }

    async fn send_card_with_uuid_opt(
        &self,
        receive_id_type: &str,
        receive_id: &str,
        card: &serde_json::Value,
        uuid: Option<&str>,
    ) -> crate::error::Result<String> {
        let mut body = serde_json::json!({
            "receive_id": receive_id,
            "msg_type": "interactive",
            "content": card.to_string()
        });
        if let Some(uuid) = uuid {
            body["uuid"] = serde_json::json!(uuid);
        }

        let text = self
            .send_with_token(
                |token| {
                    self.http
                        .post(self.endpoint(&format!(
                            "/open-apis/im/v1/messages?receive_id_type={receive_id_type}"
                        )))
                        .bearer_auth(token)
                        .json(&body)
                },
                "send card",
            )
            .await?;
        let resp: MessageResponse = parse_json(&text, "send card response")?;

        if resp.code != 0 {
            Err(api_error(
                &format!("send card error {}", resp.code),
                i64::from(resp.code),
                &resp.msg,
            ))
        } else {
            Ok(resp.data.message_id)
        }
    }

    /// Send a message of an arbitrary `msg_type` into a chat (or user),
    /// mirroring [`Self::send_card`]'s request shape. Used where the target is
    /// a chat rather than a message to reply under.
    pub async fn send_message(
        &self,
        receive_id_type: &str,
        receive_id: &str,
        msg_type: &str,
        content: &serde_json::Value,
    ) -> crate::error::Result<String> {
        let body = serde_json::json!({
            "receive_id": receive_id,
            "msg_type": msg_type,
            "content": content.to_string()
        });

        let text = self
            .send_with_token(
                |token| {
                    self.http
                        .post(self.endpoint(&format!(
                            "/open-apis/im/v1/messages?receive_id_type={receive_id_type}"
                        )))
                        .bearer_auth(token)
                        .json(&body)
                },
                "send message",
            )
            .await?;
        let resp: MessageResponse = parse_json(&text, "send message response")?;

        if resp.code != 0 {
            Err(api_error(
                &format!("send message error {}", resp.code),
                i64::from(resp.code),
                &resp.msg,
            ))
        } else {
            Ok(resp.data.message_id)
        }
    }

    /// Reply to a Feishu message, returning the sent message_id for card updates.
    pub async fn reply_text(&self, message_id: &str, text: &str) -> crate::error::Result<String> {
        let body = serde_json::json!({
            "msg_type": "interactive",
            "content": serde_json::json!({
                "config": { "wide_screen_mode": true },
                "elements": [{
                    "tag": "markdown",
                    "content": crate::feishu::card::sanitize::sanitize_markdown(text)
                }]
            }).to_string()
        });

        let text = self
            .send_with_token(
                |token| {
                    self.http
                        .post(self.endpoint(&format!("/open-apis/im/v1/messages/{message_id}/reply")))
                        .bearer_auth(token)
                        .json(&body)
                },
                "reply text",
            )
            .await?;
        let resp: MessageResponse = parse_json(&text, "reply text response")?;

        if resp.code != 0 {
            Err(crate::error::BridgeError::Feishu(format!(
                "reply error {}: {}",
                resp.code, resp.msg
            )))
        } else {
            Ok(resp.data.message_id)
        }
    }

    /// Reply to a message **in thread form** (`reply_in_thread: true`) with an
    /// interactive card, which creates a topic around the seed message when it
    /// is not already inside one. Returns `(message_id, thread_id)`: the id of
    /// the created reply (which lives INSIDE the topic, usable as an anchor to
    /// reply into it later) and the topic's `thread_id`.
    ///
    /// `thread_id` is `None` when the response carries no topic (the chat does
    /// not support topic replies) — the caller must not persist a broken
    /// mapping in that case.
    pub async fn reply_card_in_thread(
        &self,
        message_id: &str,
        card: &serde_json::Value,
    ) -> crate::error::Result<(String, Option<String>)> {
        let body = serde_json::json!({
            "msg_type": "interactive",
            "reply_in_thread": true,
            "content": card.to_string()
        });

        let text = self
            .send_with_token(
                |token| {
                    self.http
                        .post(self.endpoint(&format!("/open-apis/im/v1/messages/{message_id}/reply")))
                        .bearer_auth(token)
                        .json(&body)
                },
                "reply card in thread",
            )
            .await?;
        let resp: MessageResponse = parse_json(&text, "reply card in thread response")?;

        if resp.code != 0 {
            Err(api_error(
                &format!("reply card in thread error {}", resp.code),
                i64::from(resp.code),
                &resp.msg,
            ))
        } else {
            Ok((resp.data.message_id, resp.data.thread_id))
        }
    }

    /// Reply to a message **in thread form** (`reply_in_thread: true`) with a
    /// markdown card, which creates a topic around the seed message. Returns
    /// `(message_id, thread_id)`: the id of the created reply (which lives
    /// INSIDE the topic, usable as an anchor to reply into it later) and the
    /// new topic's `thread_id`. Used by `/topic` to open a real, UI-separated
    /// conversation.
    ///
    /// `thread_id` is `None` when the response carries no topic (the chat does
    /// not support topic replies) — the caller must not persist a broken
    /// mapping in that case.
    pub async fn reply_in_thread(
        &self,
        message_id: &str,
        text: &str,
    ) -> crate::error::Result<(String, Option<String>)> {
        self.reply_card_in_thread(message_id, &markdown_card(text)).await
    }

    /// Reply to a message with a completion notice: a short text message. When
    /// the requester's display name is known, @-mention them so the group gets
    /// a real notification; otherwise a plain reply still notifies the author.
    pub async fn reply_completion_notice(
        &self,
        message_id: &str,
        open_id: &str,
        name: Option<&str>,
        text: &str,
    ) -> crate::error::Result<String> {
        let mut content = String::new();
        if let Some(name) = name {
            let escaped = name.replace('<', "&lt;").replace('>', "&gt;");
            content.push_str(&format!("<at user_id=\"{}\">{}</at> ", open_id, escaped));
        }
        content.push_str(text);
        let body = serde_json::json!({
            "msg_type": "text",
            "content": serde_json::json!({"text": content}).to_string()
        });

        let text = self
            .send_with_token(
                |token| {
                    self.http
                        .post(self.endpoint(&format!("/open-apis/im/v1/messages/{message_id}/reply")))
                        .bearer_auth(token)
                        .json(&body)
                },
                "reply completion notice",
            )
            .await?;
        let resp: MessageResponse = parse_json(&text, "reply completion notice response")?;

        if resp.code != 0 {
            Err(crate::error::BridgeError::Feishu(format!(
                "reply completion notice error {}: {}",
                resp.code, resp.msg
            )))
        } else {
            Ok(resp.data.message_id)
        }
    }

    /// The display name of a Feishu user (`contact:user.base:readonly`).
    /// Returns `Ok(None)` on any failure (missing permission, deleted user) so
    /// callers fall back to a plain reply instead of erroring.
    ///
    /// Response shape: `GET /contact/v3/users/{open_id}` → `data.user.name`
    /// (NOT `data.name` — reading the wrong path silently returned None).
    pub async fn user_name(&self, open_id: &str) -> crate::error::Result<Option<String>> {
        let text = self
            .send_with_token(
                |token| {
                    self.http
                        .get(self.endpoint(&format!(
                            "/open-apis/contact/v3/users/{open_id}?user_id_type=open_id"
                        )))
                        .bearer_auth(token)
                },
                "user info",
            )
            .await?;
        let v: serde_json::Value = parse_json(&text, "user info")?;
        let code = v.get("code").and_then(|c| c.as_i64()).unwrap_or(-1);
        if code != 0 {
            tracing::debug!("user_name lookup failed ({code}): {}", body_snippet(&text, 200));
            return Ok(None);
        }
        let name = v["data"]["user"]["name"].as_str().map(|s| s.to_string());
        if name.is_none() {
            tracing::debug!("user_name lookup returned no name: {}", body_snippet(&text, 300));
        }
        Ok(name)
    }

    /// The display name of a Feishu chat (`im:chat:readonly`), used by the
    /// `/attach` rejection card to name the thread that currently owns a
    /// session. Best-effort `Ok(None)` on failure so callers fall back to the
    /// raw chat id.
    ///
    /// Response shape: `GET /im/v1/chats/{chat_id}` → `data.name`.
    pub async fn chat_name(&self, chat_id: &str) -> crate::error::Result<Option<String>> {
        let text = self
            .send_with_token(
                |token| {
                    self.http
                        .get(self.endpoint(&format!("/open-apis/im/v1/chats/{chat_id}")))
                        .bearer_auth(token)
                },
                "chat info",
            )
            .await?;
        let v: serde_json::Value = parse_json(&text, "chat info")?;
        let code = v.get("code").and_then(|c| c.as_i64()).unwrap_or(-1);
        if code != 0 {
            tracing::debug!("chat_name lookup failed ({code}): {}", body_snippet(&text, 200));
            return Ok(None);
        }
        let name = v["data"]["name"].as_str().map(|s| s.to_string());
        if name.is_none() {
            tracing::debug!("chat_name lookup returned no name: {}", body_snippet(&text, 300));
        }
        Ok(name)
    }

    /// Update (patch) an existing message card.
    pub async fn update_message(
        &self,
        message_id: &str,
        card_json: &serde_json::Value,
    ) -> crate::error::Result<()> {
        let body = serde_json::json!({
            "content": card_json.to_string()
        });

        let text = self
            .send_with_token(
                |token| {
                    self.http
                        .patch(self.endpoint(&format!("/open-apis/im/v1/messages/{message_id}")))
                        .bearer_auth(token)
                        .json(&body)
                },
                "update message",
            )
            .await?;
        let resp: ApiResponse = parse_json(&text, "update message response")?;

        if resp.code != 0 {
            Err(api_error(
                &format!("update error {}", resp.code),
                i64::from(resp.code),
                &resp.msg,
            ))
        } else {
            Ok(())
        }
    }

    /// Edit a non-card message in place (ADR-0083 §9). Feishu rejects an edit
    /// after its per-message edit budget is exhausted; that business refusal is
    /// distinct from an ambiguous transport error so callers can safely send a
    /// fresh copy only for the former. The per-message **frequency limit** is
    /// its own verdict (issue #1205): nothing was written and the identical body
    /// succeeds later, so `RateLimited` tells a caller to retry in place rather
    /// than treat the edit as permanently refused.
    pub async fn edit_message(
        &self,
        message_id: &str,
        msg_type: &str,
        content: &serde_json::Value,
    ) -> crate::error::Result<crate::feishu::MessageEditOutcome> {
        let body = serde_json::json!({
            "msg_type": msg_type,
            "content": content.to_string(),
        });
        let raw = self
            .send_with_token_raw(
                |token| {
                    self.http
                        .put(self.endpoint(&format!("/open-apis/im/v1/messages/{message_id}")))
                        .bearer_auth(token)
                        .json(&body)
                        .timeout(std::time::Duration::from_secs(10))
                },
                "edit message",
                BodyKind::Text,
            )
            .await?;
        let text = String::from_utf8_lossy(&raw.body).into_owned();
        // A token rejection that survived the helper's refetch+retry is a genuine
        // failure, never a benign "refused" edit (issue #1133).
        let token_rejection = |resp: &ApiResponse| {
            is_token_invalid_code(i64::from(resp.code)).then(|| {
                api_error(
                    &format!("edit message error {}", resp.code),
                    i64::from(resp.code),
                    &resp.msg,
                )
            })
        };
        // Feishu documents edit business failures (including the edit-count
        // limit) as HTTP 400 JSON. Inspect this endpoint's documented body
        // before delegating ordinary success/HTTP failures to the classifier.
        if raw.status == reqwest::StatusCode::BAD_REQUEST {
            if let Ok(resp) = serde_json::from_str::<ApiResponse>(&text)
                && resp.code != 0
            {
                if let Some(error) = token_rejection(&resp) {
                    return Err(error);
                }
                tracing::warn!("Feishu refused message edit {}: {}", resp.code, resp.msg);
                return Ok(edit_refusal_outcome(i64::from(resp.code)));
            }
            return Err(crate::error::BridgeError::FeishuHttp {
                status: reqwest::StatusCode::BAD_REQUEST.as_u16(),
                detail: format!("edit message HTTP 400: {}", body_snippet(&text, 200)),
            });
        }
        // A non-400 refusal status can carry the same frequency-limit code (an
        // HTTP 429 body, say). `classify_body` types it as "did not land", so
        // normalize it to this endpoint's one verdict instead of a "may have
        // landed" error.
        let text = match classify_body(raw.status, text, "edit message") {
            Err(error) if error.is_rate_limited() => {
                return Ok(crate::feishu::MessageEditOutcome::RateLimited);
            }
            other => other?,
        };
        let resp: ApiResponse = parse_json(&text, "edit message response")?;
        if resp.code == MESSAGE_EDIT_LIMIT_REACHED_CODE {
            tracing::warn!("Feishu refused message edit {}: {}", resp.code, resp.msg);
            Ok(crate::feishu::MessageEditOutcome::EditLimitReached)
        } else if resp.code != 0 {
            if let Some(error) = token_rejection(&resp) {
                return Err(error);
            }
            tracing::warn!("Feishu refused message edit {}: {}", resp.code, resp.msg);
            Ok(edit_refusal_outcome(i64::from(resp.code)))
        } else {
            Ok(crate::feishu::MessageEditOutcome::Updated)
        }
    }

    /// Set or clear a Chat/Topic's **Instant Reminder** (`time_sensitive`,
    /// ADR-0043). A group targets its own chat (`feed_cards/{chat_id}`); a bot
    /// p2p chat targets the fixed `bot_time_sentive` feed card.
    /// `user_ids` are the open_ids whose message lists are pinned — the turn's
    /// requester; Feishu requires at least one. Requires the
    /// `im:datasync.feed_card.time_sensitive:write` scope; a missing scope or
    /// any other failure surfaces as an error (the bridge logs it).
    pub async fn set_instant_reminder(
        &self,
        chat_id: &str,
        is_group: bool,
        user_ids: &[String],
        on: bool,
    ) -> crate::error::Result<()> {
        let feed_card = if is_group { chat_id } else { "bot_time_sentive" };
        let body = serde_json::json!({
            "time_sensitive": on,
            "user_ids": user_ids,
        });

        let text = self
            .send_with_token(
                |token| {
                    self.http
                        .patch(self.endpoint(&format!("/open-apis/im/v2/feed_cards/{feed_card}")))
                        .query(&[("user_id_type", "open_id")])
                        .bearer_auth(token)
                        .json(&body)
                },
                "instant reminder",
            )
            .await?;
        let resp: ApiResponse = parse_json(&text, "instant reminder response")?;

        if resp.code != 0 {
            Err(crate::error::BridgeError::Feishu(format!(
                "instant reminder error {}: {}",
                resp.code, resp.msg
            )))
        } else {
            Ok(())
        }
    }

    /// Pin a message into its Chat/Topic's **pinned-message list**
    /// (`POST /im/v1/pins`, ADR-0043 amendment): the in-chat companion to the
    /// list-level Instant Reminder, pointing at the exact message waiting on
    /// the user.
    ///
    /// Feishu is NOT idempotent here: pinning an already-pinned message can
    /// fail (observed 500/2200 on a rapid repeat). The caller (the card-pin
    /// tracker) owns single-shot semantics; unpinning is safe to repeat.
    pub async fn pin_message(&self, message_id: &str) -> crate::error::Result<()> {
        let text = self
            .send_with_token(
                |token| {
                    self.http
                        .post(self.endpoint("/open-apis/im/v1/pins"))
                        .bearer_auth(token)
                        .json(&serde_json::json!({ "message_id": message_id }))
                },
                "pin message",
            )
            .await?;
        let resp: ApiResponse = parse_json(&text, "pin message response")?;

        if resp.code != 0 {
            Err(crate::error::BridgeError::Feishu(format!(
                "pin message error {}: {}",
                resp.code, resp.msg
            )))
        } else {
            Ok(())
        }
    }

    /// Remove a message from its Chat/Topic's pinned-message list
    /// (`DELETE /im/v1/pins/{message_id}`, ADR-0043 amendment). Success is
    /// reported even when the message was not pinned, so this is safe to call
    /// on a message the user already unpinned by hand.
    pub async fn unpin_message(&self, message_id: &str) -> crate::error::Result<()> {
        let text = self
            .send_with_token(
                |token| {
                    self.http
                        .delete(self.endpoint(&format!("/open-apis/im/v1/pins/{message_id}")))
                        .bearer_auth(token)
                },
                "unpin message",
            )
            .await?;
        let resp: ApiResponse = parse_json(&text, "unpin message response")?;

        if resp.code != 0 {
            Err(crate::error::BridgeError::Feishu(format!(
                "unpin message error {}: {}",
                resp.code, resp.msg
            )))
        } else {
            Ok(())
        }
    }

    /// List the most recent messages in a chat or topic (newest first, a single
    /// page of 50). Production use: `resolve_topic_anchor` scans a topic's
    /// messages for the newest cola message to anchor a card reply — the send
    /// API cannot target a `thread_id`.
    pub async fn list_messages(
        &self,
        container_id_type: &str,
        container_id: &str,
    ) -> crate::error::Result<Vec<ChatMessage>> {
        let query = [
            ("container_id_type", container_id_type.to_string()),
            ("container_id", container_id.to_string()),
            // Newest first, so the newest cola message is on the first page
            // even once a topic passes 50 messages.
            ("sort_type", "ByCreateTimeDesc".to_string()),
            ("page_size", "50".to_string()),
        ];
        Ok(self.list_messages_page(&query).await?.items)
    }

    async fn list_messages_page(&self, query: &[(&str, String)]) -> crate::error::Result<MessagesData> {
        let text = self
            .send_with_token(
                |token| {
                    self.http
                        .get(self.endpoint("/open-apis/im/v1/messages"))
                        .query(query)
                        .bearer_auth(token)
                },
                "list messages",
            )
            .await?;
        let resp: MessagesResponse = parse_json(&text, "list messages response")?;

        if resp.code != 0 {
            Err(crate::error::BridgeError::Feishu(format!(
                "list messages error {}: {}",
                resp.code, resp.msg
            )))
        } else {
            Ok(resp.data)
        }
    }

    /// Whether a bot `interactive` message whose `user_card_content` contains
    /// `marker` exists in the conversation at or after `since_ms`. Pages
    /// newest-first, stopping once a row is older than the cutoff; the chat
    /// container also asks Feishu for `start_time` (its API accepts a time
    /// range, while the thread container does not). Used to reconcile a follow
    /// notification after the one-hour message-`uuid` dedupe window expires.
    pub async fn has_bot_message_with_marker(
        &self,
        container_id_type: &str,
        container_id: &str,
        marker: &str,
        since_ms: i64,
    ) -> crate::error::Result<bool> {
        let mut page_token: Option<String> = None;
        let mut seen = std::collections::HashSet::new();
        loop {
            let mut query: Vec<(&str, String)> = vec![
                ("container_id_type", container_id_type.to_string()),
                ("container_id", container_id.to_string()),
                ("sort_type", "ByCreateTimeDesc".to_string()),
                ("page_size", "50".to_string()),
                ("card_msg_content_type", "user_card_content".to_string()),
            ];
            if container_id_type == "chat" {
                query.push(("start_time", (since_ms.max(0) / 1000).to_string()));
            }
            if let Some(token) = &page_token {
                query.push(("page_token", token.clone()));
            }
            let page = self.list_messages_page(&query).await?;
            for message in &page.items {
                if message.contains_marker(marker) {
                    return Ok(true);
                }
                if message.create_time_ms().is_some_and(|created| created < since_ms) {
                    return Ok(false);
                }
            }
            if !page.has_more {
                return Ok(false);
            }
            let Some(next) = page.page_token.filter(|token| !token.is_empty()) else {
                return Err(crate::error::BridgeError::Feishu(
                    "list messages reported more pages without a page_token".to_string(),
                ));
            };
            if !seen.insert(next.clone()) {
                return Err(crate::error::BridgeError::Feishu(format!(
                    "list messages repeated page_token `{next}`"
                )));
            }
            page_token = Some(next);
        }
    }

    /// Fetch a message by id (`GET /im/v1/messages/{id}`), returning the fields
    /// cola needs for quote injection. `card_msg_content_type=raw_card_content`
    /// keeps card internals instead of a template, and Feishu documents the
    /// parameter as inert for every other `msg_type` — but a Card JSON 2.0
    /// card comes back as the CardKit wrapper (`{"json_card": …}`), not
    /// readable prose. A quoting caller therefore falls back to
    /// [`Self::get_card_view`] when this text is empty (#1302).
    ///
    /// Requires the `im:message` permission. Any failure (missing permission,
    /// deleted message) surfaces as an error; callers degrade to text-only.
    pub async fn get_message(&self, message_id: &str) -> crate::error::Result<FeishuMessage> {
        let text = self
            .send_with_token(
                |token| {
                    self.http
                        .get(self.endpoint(&format!(
                            "/open-apis/im/v1/messages/{message_id}?card_msg_content_type=raw_card_content"
                        )))
                        .bearer_auth(token)
                        .timeout(std::time::Duration::from_secs(5))
                },
                "get message",
            )
            .await?;
        let v: serde_json::Value = parse_json(&text, "get_message")?;
        let code = v.get("code").and_then(|c| c.as_i64()).unwrap_or(-1);
        if code != 0 {
            return Err(crate::error::BridgeError::Feishu(format!(
                "get message error {code}: {}",
                body_snippet(&text, 300)
            )));
        }
        // A merged forward answers with its root message PLUS every sub-message,
        // linked by `upper_message_id` — so the whole transcript arrives in this
        // one response and nothing is dropped here (#1350).
        let items: Vec<FetchedItem> = v["data"]["items"]
            .as_array()
            .map(|rows| rows.iter().map(fetched_item).collect())
            .unwrap_or_default();
        let Some(item) = items.first() else {
            return Err(crate::error::BridgeError::Feishu(format!(
                "get message error: no data for {message_id} — body: {}",
                body_snippet(&text, 300)
            )));
        };
        Ok(FeishuMessage {
            msg_type: item.msg_type.clone(),
            content: item.content.clone(),
            mentions: item.mentions.clone(),
            items,
        })
    }

    /// Fetch a card message's currently rendered view
    /// (`GET /im/v1/messages/{id}?card_msg_content_type=user_card_content`):
    /// the schema-2.0 card JSON the PATCH API accepts back verbatim. Not
    /// `raw_card_content` — that form is CardKit-internal and a PATCH of it is
    /// rejected (`unknown property: id`).
    ///
    /// The durable reap (ADR-0063, #434 acceptance feedback) reads a card this
    /// way to keep the card's existing body while it restamps the header;
    /// Quoted Context reads it when a card's raw form is the unreadable
    /// CardKit wrapper (#1302). Requires the `im:message` permission. Any
    /// failure (missing permission, deleted message, a non-card message,
    /// unparseable content) surfaces as an error; the reap degrades to its bare
    /// ending, never to a guess, and a quote degrades to text-only.
    pub async fn get_card_view(&self, message_id: &str) -> crate::error::Result<serde_json::Value> {
        let text = self
            .send_with_token(
                |token| {
                    self.http
                        .get(self.endpoint(&format!(
                            "/open-apis/im/v1/messages/{message_id}?card_msg_content_type=user_card_content"
                        )))
                        .bearer_auth(token)
                        .timeout(std::time::Duration::from_secs(5))
                },
                "get card view",
            )
            .await?;
        let v: serde_json::Value = parse_json(&text, "get_card_view")?;
        let code = v.get("code").and_then(|c| c.as_i64()).unwrap_or(-1);
        if code != 0 {
            return Err(crate::error::BridgeError::Feishu(format!(
                "get card view error {code}: {}",
                body_snippet(&text, 300)
            )));
        }
        let Some(item) = v["data"]["items"].get(0) else {
            return Err(crate::error::BridgeError::Feishu(format!(
                "get card view error: no data for {message_id} — body: {}",
                body_snippet(&text, 300)
            )));
        };
        let content = item["body"]["content"].as_str().unwrap_or_default();
        let view: serde_json::Value = parse_json(content, "get_card_view content")?;
        Ok(view)
    }

    /// ADR-0131 §7: the most an image download may take. An image is a
    /// screenshot beside its caption, not the turn's payload.
    const IMAGE_DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

    /// Download an image embedded in a message (`GET /im/v1/messages/{id}/resources/{key}?type=image`),
    /// returning its bytes and the server-declared content type. Requires the
    /// `im:message` permission (already held); callers degrade to a `[图片]`
    /// placeholder on error.
    pub async fn download_image(
        &self,
        message_id: &str,
        image_key: &str,
    ) -> crate::error::Result<ImageAttachment> {
        let raw = self
            .send_with_token_raw(
                |token| {
                    self.http
                        .get(self.endpoint(&format!(
                            "/open-apis/im/v1/messages/{message_id}/resources/{image_key}?type=image"
                        )))
                        .bearer_auth(token)
                        .timeout(Self::IMAGE_DOWNLOAD_TIMEOUT)
                },
                "download image",
                BodyKind::Binary,
            )
            .await?;
        if !raw.status.is_success() {
            let text = String::from_utf8_lossy(&raw.body);
            return Err(crate::error::BridgeError::Feishu(format!(
                "download image failed: {}: {}",
                raw.status,
                body_snippet(&text, 300)
            )));
        }
        let mime = raw
            .headers
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("image/png")
            .to_string();
        Ok(ImageAttachment { mime, data: raw.body })
    }

    /// ADR-0131 §7: a file is commonly larger than an image and a slow one
    /// must not discard the rest of the turn, so it gets a longer bound.
    const FILE_DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

    /// Download a file attached to a message (`GET
    /// /im/v1/messages/{id}/resources/{key}?type=file`, ADR-0076's inbound
    /// amendment), returning its bytes, the server-declared content type and the
    /// caller-supplied display name (`name`, from the message content's
    /// `file_name`). The `file` resource type and its 30s timeout distinguish
    /// it from the image download (10s): a file is commonly larger, and a slow
    /// one must not discard the rest of the turn. Requires the `im:message`
    /// permission (already held); a caller reports a failure instead of
    /// dropping the file silently.
    pub async fn download_file(
        &self,
        message_id: &str,
        file_key: &str,
        name: &str,
    ) -> crate::error::Result<FileAttachment> {
        let raw = self
            .send_with_token_raw(
                |token| {
                    self.http
                        .get(self.endpoint(&format!(
                            "/open-apis/im/v1/messages/{message_id}/resources/{file_key}?type=file"
                        )))
                        .bearer_auth(token)
                        .timeout(Self::FILE_DOWNLOAD_TIMEOUT)
                },
                "download file",
                BodyKind::Binary,
            )
            .await?;
        if !raw.status.is_success() {
            let text = String::from_utf8_lossy(&raw.body);
            return Err(crate::error::BridgeError::Feishu(format!(
                "download file failed: {}: {}",
                raw.status,
                body_snippet(&text, 300)
            )));
        }
        // The declared type may be the generic `application/octet-stream`; the
        // classifier derives the real one from the name then (ADR-0076).
        let mime = raw
            .headers
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        Ok(FileAttachment {
            mime,
            name: name.to_string(),
            data: raw.body,
        })
    }

    /// Upload an image to Feishu (`POST /open-apis/im/v1/images`, multipart
    /// `image_type=message`, scope `im:resource`), returning the reusable
    /// `image_key` a card's `img` element references (ADR-0076). The multipart
    /// body is hand-built: cola's reqwest is compiled without its `multipart`
    /// feature, and the one shape needed is two parts, so a new dependency
    /// (`mime_guess`/`multer`) is not worth it.
    pub async fn upload_image(&self, bytes: &[u8], mime: &str) -> crate::error::Result<String> {
        let text = self
            .send_with_token(
                |token| {
                    self.http
                        .post(self.endpoint("/open-apis/im/v1/images"))
                        .bearer_auth(token)
                        .header(
                            reqwest::header::CONTENT_TYPE,
                            format!("multipart/form-data; boundary={IMAGE_UPLOAD_BOUNDARY}"),
                        )
                        .body(image_upload_body(IMAGE_UPLOAD_BOUNDARY, mime, bytes))
                        // Bound the transfer like the client's other
                        // byte-carrying call (`download_image`, 10s): a stalled
                        // upload must never hold up the render pass or the poll
                        // loop that awaits it (ADR-0076).
                        .timeout(std::time::Duration::from_secs(10))
                },
                "upload image",
            )
            .await?;
        let resp: ImageUploadResponse = parse_json(&text, "upload image response")?;

        if resp.code != 0 {
            return Err(api_error(
                &format!("upload image error {}", resp.code),
                i64::from(resp.code),
                &resp.msg,
            ));
        }
        resp.data.image_key.filter(|key| !key.is_empty()).ok_or_else(|| {
            crate::error::BridgeError::Feishu(format!("upload image missing image_key — body: {text}"))
        })
    }

    /// Upload a file to Feishu (`POST /open-apis/im/v1/files`, multipart
    /// `file_type` + `file_name` + the bytes, scope `im:resource`), returning
    /// the reusable `file_key` a `msg_type:"file"` message references
    /// (ADR-0076). The multipart body is hand-built like
    /// [`Self::upload_image`]'s: cola's reqwest has no `multipart` feature, and
    /// the shape is three parts, so no new dependency is worth it.
    pub async fn upload_file(
        &self,
        bytes: &[u8],
        file_type: &str,
        file_name: &str,
    ) -> crate::error::Result<String> {
        let text = self
            .send_with_token(
                |token| {
                    self.http
                        .post(self.endpoint("/open-apis/im/v1/files"))
                        .bearer_auth(token)
                        .header(
                            reqwest::header::CONTENT_TYPE,
                            format!("multipart/form-data; boundary={FILE_UPLOAD_BOUNDARY}"),
                        )
                        .body(file_upload_body(
                            FILE_UPLOAD_BOUNDARY,
                            file_type,
                            file_name,
                            bytes,
                        ))
                        // Bound the transfer like the client's other
                        // byte-carrying calls (`upload_image`, `download_image`):
                        // a stalled upload must never hold up the render pass or
                        // the poll loop that awaits it.
                        .timeout(std::time::Duration::from_secs(10))
                },
                "upload file",
            )
            .await?;
        let resp: FileUploadResponse = parse_json(&text, "upload file response")?;

        if resp.code != 0 {
            return Err(api_error(
                &format!("upload file error {}", resp.code),
                i64::from(resp.code),
                &resp.msg,
            ));
        }
        resp.data.file_key.filter(|key| !key.is_empty()).ok_or_else(|| {
            crate::error::BridgeError::Feishu(format!("upload file missing file_key — body: {text}"))
        })
    }

    /// Send a message of an arbitrary `msg_type` as a reply under `message_id`
    /// (ADR-0076): the send path for a File Message (`msg_type:"file"`,
    /// `content` `{"file_key": …}`). The body OMITS `reply_in_thread`, so Feishu
    /// decides the container from the target card itself (ADR-0076's amendment):
    /// when the card is already in thread form the reply lands in that same
    /// topic, and when the card is at chat level the reply is a plain quoted
    /// reply that creates no topic. Returns the created message id and the
    /// topic's `thread_id` (`None` when the reply created no topic, or when the
    /// chat does not support topic replies).
    pub async fn reply_message(
        &self,
        message_id: &str,
        msg_type: &str,
        content: &serde_json::Value,
    ) -> crate::error::Result<(String, Option<String>)> {
        let body = serde_json::json!({
            "msg_type": msg_type,
            "content": content.to_string(),
        });

        let text = self
            .send_with_token(
                |token| {
                    self.http
                        .post(self.endpoint(&format!("/open-apis/im/v1/messages/{message_id}/reply")))
                        .bearer_auth(token)
                        .json(&body)
                        // Bound the send like the client's other byte-carrying
                        // calls (`upload_image`, `upload_file`,
                        // `download_image`): the render pass awaits this before
                        // the card can render, so a hung request must never
                        // block the card (ADR-0076, #649).
                        .timeout(std::time::Duration::from_secs(10))
                },
                "reply message",
            )
            .await?;
        let resp: MessageResponse = parse_json(&text, "reply message response")?;

        if resp.code != 0 {
            Err(api_error(
                &format!("reply message error {}", resp.code),
                i64::from(resp.code),
                &resp.msg,
            ))
        } else {
            Ok((resp.data.message_id, resp.data.thread_id))
        }
    }
}

/// The boundary token for the hand-built image-upload body (see
/// [`Client::upload_image`]).
const IMAGE_UPLOAD_BOUNDARY: &str = "----colaImageBoundary";

/// One field of a hand-built `multipart/form-data` body (see [`multipart_body`]):
/// a plain text field, or a byte-carrying file part with its own filename and
/// content type.
enum MultipartField<'a> {
    /// A plain `name="…"` text field.
    Text { name: &'a str, value: &'a str },
    /// A `name="…"; filename="…"` part carrying raw `bytes`.
    Bytes {
        name: &'a str,
        filename: &'a str,
        content_type: &'a str,
        bytes: &'a [u8],
    },
}

/// The `multipart/form-data` body for `fields`, with `boundary` framing
/// (RFC 7578): each part's `\r\n`-separated headers, then its value, then the
/// closing `--boundary--`. The one hand-built body both the image and file
/// uploads use — cola's reqwest has no `multipart` feature, so the framing lives
/// here once instead of in two near-identical builders (ADR-0076).
fn multipart_body(boundary: &str, fields: &[MultipartField<'_>]) -> Vec<u8> {
    let mut body = Vec::new();
    for field in fields {
        match field {
            MultipartField::Text { name, value } => {
                body.extend_from_slice(
                    format!(
                        "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
                    )
                    .as_bytes(),
                );
            }
            MultipartField::Bytes {
                name,
                filename,
                content_type,
                bytes,
            } => {
                body.extend_from_slice(
                    format!(
                        "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: {content_type}\r\n\r\n"
                    )
                    .as_bytes(),
                );
                body.extend_from_slice(bytes);
                body.extend_from_slice(b"\r\n");
            }
        }
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

/// A file name safe to interpolate into a `multipart/form-data` body (ADR-0076,
/// #649): CR/LF are stripped (they would forge a new header or boundary) and `"`
/// is replaced with `'` (it would close the quoted `filename` parameter early),
/// so a server-reported name can never break the framing. Never empty: a name
/// that sanitizes to nothing reads `file`.
fn sanitize_multipart_filename(name: &str) -> String {
    let sanitized: String = name
        .chars()
        .filter(|c| *c != '\r' && *c != '\n')
        .map(|c| if c == '"' { '\'' } else { c })
        .collect();
    if sanitized.is_empty() {
        "file".to_string()
    } else {
        sanitized
    }
}

/// The `multipart/form-data` body Feishu's image upload expects: the
/// `image_type` part (`message`) and the image part carrying `bytes` with its
/// mime (ADR-0076).
fn image_upload_body(boundary: &str, mime: &str, bytes: &[u8]) -> Vec<u8> {
    multipart_body(
        boundary,
        &[
            MultipartField::Text {
                name: "image_type",
                value: "message",
            },
            MultipartField::Bytes {
                name: "image",
                filename: "image",
                content_type: mime,
                bytes,
            },
        ],
    )
}

/// The boundary token for the hand-built file-upload body (see
/// [`Client::upload_file`]).
const FILE_UPLOAD_BOUNDARY: &str = "----colaFileBoundary";

/// The `multipart/form-data` body Feishu's file upload expects: the `file_type`
/// and `file_name` parts, then the file part carrying `bytes` under the
/// sanitized `file_name` (ADR-0076, #649).
fn file_upload_body(boundary: &str, file_type: &str, file_name: &str, bytes: &[u8]) -> Vec<u8> {
    let file_name = sanitize_multipart_filename(file_name);
    multipart_body(
        boundary,
        &[
            MultipartField::Text {
                name: "file_type",
                value: file_type,
            },
            MultipartField::Text {
                name: "file_name",
                value: &file_name,
            },
            MultipartField::Bytes {
                name: "file",
                filename: &file_name,
                content_type: "application/octet-stream",
                bytes,
            },
        ],
    )
}

/// A minimal interactive card carrying one markdown element — the shape
/// `reply_in_thread` and the topic cover card use (ADR-0023). The text is
/// sanitized for Feishu's card dialect at the one place the shape is written.
pub(crate) fn markdown_card(text: &str) -> serde_json::Value {
    serde_json::json!({
        "config": { "wide_screen_mode": true },
        "elements": [{
            "tag": "markdown",
            "content": crate::feishu::card::sanitize::sanitize_markdown(text)
        }]
    })
}

#[derive(Debug, Deserialize)]
struct WsEndpointResponse {
    code: i32,
    msg: String,
    data: WsEndpointData,
}

#[derive(Debug, Deserialize)]
struct WsEndpointData {
    #[serde(rename = "URL")]
    url: String,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    code: i32,
    msg: String,
    #[serde(default)]
    tenant_access_token: String,
    #[serde(default)]
    expire: i64,
}

#[derive(Debug, Deserialize)]
struct ApiResponse {
    code: i32,
    msg: String,
}

#[derive(Debug, Deserialize)]
struct MessageResponse {
    code: i32,
    msg: String,
    data: MessageData,
}

#[derive(Debug, Deserialize)]
struct MessageData {
    message_id: String,
    /// Present on replies sent in thread form (`reply_in_thread: true`): the
    /// id of the topic created around the seed message.
    #[serde(default)]
    thread_id: Option<String>,
}

/// Feishu's image-upload answer (`POST /open-apis/im/v1/images`): the reusable
/// `image_key` under `data`.
#[derive(Debug, Deserialize)]
struct ImageUploadResponse {
    code: i32,
    msg: String,
    #[serde(default)]
    data: ImageUploadData,
}

#[derive(Debug, Default, Deserialize)]
struct ImageUploadData {
    #[serde(default)]
    image_key: Option<String>,
}

/// Feishu's file-upload answer (`POST /open-apis/im/v1/files`): the reusable
/// `file_key` under `data`.
#[derive(Debug, Deserialize)]
struct FileUploadResponse {
    code: i32,
    msg: String,
    #[serde(default)]
    data: FileUploadData,
}

#[derive(Debug, Default, Deserialize)]
struct FileUploadData {
    #[serde(default)]
    file_key: Option<String>,
}

/// A message returned by `list_messages` — the newest-first page
/// `resolve_topic_anchor` scans for a reply anchor.
#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct ChatMessage {
    #[serde(rename = "message_id")]
    pub message_id: String,
    #[serde(rename = "msg_type")]
    pub msg_type: String,
    #[serde(rename = "create_time")]
    pub create_time: String,
    #[serde(rename = "chat_id")]
    pub chat_id: String,
    #[serde(default)]
    pub sender: Option<ChatMessageSender>,
    #[serde(default)]
    pub body: Option<serde_json::Value>,
}

impl ChatMessage {
    fn create_time_ms(&self) -> Option<i64> {
        self.create_time.parse().ok()
    }

    /// Whether this is a bot interactive card whose returned content carries
    /// `marker`. The sender check rejects a user text quoting a marker, and
    /// `msg_type` rejects non-card messages.
    pub fn contains_marker(&self, marker: &str) -> bool {
        if self.msg_type != "interactive"
            || self
                .sender
                .as_ref()
                .and_then(|sender| sender.sender_type.as_deref())
                != Some("app")
        {
            return false;
        }
        self.body.as_ref().is_some_and(|body| {
            body.get("content")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|content| content.contains(marker))
                || body.as_str().is_some_and(|content| content.contains(marker))
        })
    }
}

/// A message fetched by id (`get_message`), carrying the fields cola needs for
/// quote injection: the message type, raw content and mentions. `items` carries
/// the whole `data.items` response: one row for an ordinary message, and the
/// root plus every sub-message for a **Merged Forward** (#1350).
#[derive(Debug, Clone)]
pub struct FeishuMessage {
    pub msg_type: String,
    pub content: String,
    pub mentions: Vec<crate::feishu::event::Mention>,
    pub items: Vec<FetchedItem>,
}

/// One row of a fetched message response. A merged forward's tree is rebuilt
/// from `upper_message_id`; the sender fields and `create_time` exist only so
/// the transcript renderer can label and date each entry.
#[derive(Debug, Clone)]
pub struct FetchedItem {
    pub message_id: String,
    pub upper_message_id: Option<String>,
    /// The message this row replies to. `upper_message_id` stays the forward
    /// tree's parent; a reply marker is emitted only when this id names another
    /// row of the same fetched tree (#1360).
    pub parent_id: Option<String>,
    pub msg_type: String,
    pub content: String,
    pub mentions: Vec<crate::feishu::event::Mention>,
    pub sender_id: Option<String>,
    pub sender_type: Option<String>,
    /// `create_time` as epoch milliseconds; `None` when the field is absent or
    /// not a number (the renderer then omits the timestamp).
    pub create_time: Option<i64>,
}

/// Parse one `data.items` row. Every field degrades to its empty value rather
/// than failing the whole response: a row cola cannot label is still readable
/// transcript content.
fn fetched_item(row: &serde_json::Value) -> FetchedItem {
    let mentions: Vec<crate::feishu::event::Mention> = serde_json::from_value(
        row.get("mentions")
            .cloned()
            .unwrap_or_else(|| serde_json::json!([])),
    )
    .unwrap_or_default();
    let sender = row.get("sender");
    FetchedItem {
        message_id: row["message_id"].as_str().unwrap_or_default().to_string(),
        upper_message_id: row["upper_message_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_string),
        parent_id: row["parent_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_string),
        msg_type: row["msg_type"].as_str().unwrap_or_default().to_string(),
        content: row["body"]["content"].as_str().unwrap_or_default().to_string(),
        mentions,
        sender_id: sender.and_then(|s| s["id"].as_str()).map(str::to_string),
        sender_type: sender.and_then(|s| s["sender_type"].as_str()).map(str::to_string),
        create_time: row["create_time"]
            .as_str()
            .and_then(|ms| ms.parse().ok())
            .or_else(|| row["create_time"].as_i64()),
    }
}

/// A downloaded Feishu image, ready to be attached to a prompt as a vision
/// file part. It carries no name — an image message has none (ADR-0076).
#[derive(Debug, Clone)]
pub struct ImageAttachment {
    pub mime: String,
    pub data: Vec<u8>,
}

/// A downloaded Feishu file (a `file` message or a rich-text message's
/// top-level `files[]` entry), ready to be attached to a prompt as a file part
/// (ADR-0076's inbound amendment). `mime` is the resource response's declared
/// type (possibly the generic `application/octet-stream`, decided by the
/// classifier later), `name` the display name from the message content.
#[derive(Debug, Clone)]
pub struct FileAttachment {
    pub mime: String,
    pub name: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct ChatMessageSender {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(rename = "sender_type", default)]
    pub sender_type: Option<String>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct MessagesResponse {
    code: i32,
    msg: String,
    data: MessagesData,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct MessagesData {
    #[serde(default)]
    items: Vec<ChatMessage>,
    #[serde(default)]
    has_more: bool,
    #[serde(default)]
    page_token: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_http::{RecordedRequest, TestHttpServer};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const TOKEN_PATH: &str = "/open-apis/auth/v3/tenant_access_token/internal";

    fn test_config() -> FeishuConfig {
        FeishuConfig {
            app_id: "cli_test".into(),
            app_secret: "secret_test".into(),
        }
    }

    async fn token_server(response: serde_json::Value) -> TestHttpServer {
        let server = TestHttpServer::start().await;
        server.route("POST", TOKEN_PATH, 200, response.to_string());
        server
    }

    /// A server with a working token route plus a client pointed at it.
    async fn wire_client() -> (TestHttpServer, Client) {
        let server = token_server(serde_json::json!({
            "code": 0,
            "msg": "ok",
            "tenant_access_token": "t-abc",
            "expire": 7200,
        }))
        .await;
        let client = without_env_proxy(Client::with_base_url(test_config(), server.base_url()));
        (server, client)
    }

    /// Swap a test client's transport so loopback traffic never goes through
    /// the developer machine's env proxy (ticket 09). The client itself is the
    /// production one built by `with_base_url` under test (ADR-0031).
    fn without_env_proxy(mut client: Client) -> Client {
        client.http = crate::test_http::no_proxy_transport();
        client
    }

    /// The request under test (the token fetch comes first in the log).
    fn last_request(server: &TestHttpServer) -> RecordedRequest {
        server.requests().pop().expect("a request should have been sent")
    }

    fn body_json(request: &RecordedRequest) -> serde_json::Value {
        serde_json::from_str(&request.body).expect("request body should be JSON")
    }

    /// Parse the JSON string inside a message `content` field (a card or text).
    fn send_content(request: &RecordedRequest) -> serde_json::Value {
        let body = body_json(request);
        serde_json::from_str(body["content"].as_str().expect("content should be a string"))
            .expect("content should be JSON")
    }

    /// Unwrap a client error, asserting it is a Feishu error, and return its
    /// message.
    fn feishu_error(err: crate::error::BridgeError) -> String {
        match err {
            crate::error::BridgeError::Feishu(message) => message,
            // The HTTP-status variant carries the same `"<what> HTTP <status>: <body>"`
            // detail, and a body this build cannot decode has its own variant
            // (issue #1103); all three spellings are "a Feishu error" here.
            crate::error::BridgeError::FeishuHttp { detail, .. } => detail,
            crate::error::BridgeError::FeishuParse(detail) => detail,
            other => panic!("expected a Feishu error, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn get_access_token_posts_credentials_and_returns_token() {
        let server = token_server(serde_json::json!({
            "code": 0,
            "msg": "ok",
            "tenant_access_token": "t-abc",
            "expire": 7200,
        }))
        .await;
        let client = without_env_proxy(Client::with_base_url(test_config(), server.base_url()));

        let token = client.get_access_token().await.unwrap();
        assert_eq!(token, "t-abc");

        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, TOKEN_PATH);
        assert_eq!(requests[0].header("content-type"), Some("application/json"));
        let body: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body["app_id"], "cli_test");
        assert_eq!(body["app_secret"], "secret_test");
    }

    #[tokio::test]
    async fn get_access_token_caches_until_expiry() {
        let server = token_server(serde_json::json!({
            "code": 0,
            "msg": "ok",
            "tenant_access_token": "t-abc",
            "expire": 7200,
        }))
        .await;
        let client = without_env_proxy(Client::with_base_url(test_config(), server.base_url()));

        assert_eq!(client.get_access_token().await.unwrap(), "t-abc");
        assert_eq!(client.get_access_token().await.unwrap(), "t-abc");
        assert_eq!(server.request_count(), 1, "a cached token must not re-request");
        assert_eq!(server.requests()[0].path, TOKEN_PATH);
    }

    #[tokio::test]
    async fn get_access_token_refetches_after_expiry() {
        // expire == 60 leaves zero cache lifetime, so the next call refetches.
        let server = token_server(serde_json::json!({
            "code": 0,
            "msg": "ok",
            "tenant_access_token": "t-abc",
            "expire": 60,
        }))
        .await;
        let client = without_env_proxy(Client::with_base_url(test_config(), server.base_url()));

        assert_eq!(client.get_access_token().await.unwrap(), "t-abc");
        assert_eq!(client.get_access_token().await.unwrap(), "t-abc");
        assert_eq!(server.request_count(), 2, "an expired token must be refetched");
        for request in server.requests() {
            assert_eq!(request.path, TOKEN_PATH);
        }
    }

    #[tokio::test]
    async fn get_access_token_refetches_on_a_negative_expiry() {
        // A negative `expire` must mean "already expired", not wrap into a
        // near-infinite cache lifetime (and an `Instant` overflow).
        let server = token_server(serde_json::json!({
            "code": 0,
            "msg": "ok",
            "tenant_access_token": "t-abc",
            "expire": -1,
        }))
        .await;
        let client = without_env_proxy(Client::with_base_url(test_config(), server.base_url()));

        assert_eq!(client.get_access_token().await.unwrap(), "t-abc");
        assert_eq!(client.get_access_token().await.unwrap(), "t-abc");
        assert_eq!(
            server.request_count(),
            2,
            "a negative lifetime must not be cached"
        );
    }

    #[tokio::test]
    async fn get_access_token_maps_business_error_code() {
        let server = token_server(serde_json::json!({
            "code": 10003,
            "msg": "invalid app_secret",
        }))
        .await;
        let client = without_env_proxy(Client::with_base_url(test_config(), server.base_url()));

        let message = feishu_error(client.get_access_token().await.unwrap_err());
        assert!(
            message.contains("token error 10003"),
            "unexpected error: {message}"
        );
        assert!(
            message.contains("invalid app_secret"),
            "unexpected error: {message}"
        );
        assert_eq!(server.request_count(), 1);
        assert_eq!(server.requests()[0].path, TOKEN_PATH);
    }

    /// A token route that hands out `names` in order, repeating the last, and
    /// reports how many token fetches it served.
    fn scripted_token_route(server: &TestHttpServer, names: Vec<&'static str>) -> Arc<AtomicUsize> {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        server.route_dynamic("POST", TOKEN_PATH, move |_request| {
            let call = counter.fetch_add(1, Ordering::SeqCst);
            let token = *names.get(call).unwrap_or(&names[names.len() - 1]);
            crate::test_http::DynamicResponse::new(
                200,
                "application/json",
                serde_json::json!({
                    "code": 0,
                    "msg": "ok",
                    "tenant_access_token": token,
                    "expire": 7200,
                })
                .to_string(),
            )
        });
        calls
    }

    /// #1133: a business call answered `99991663` in a 2xx body must drop the
    /// cached token, refetch, and retry the SAME request exactly once.
    #[tokio::test]
    async fn a_rejected_cached_token_is_refetched_and_the_request_retried() {
        let server = TestHttpServer::start().await;
        let token_calls = scripted_token_route(&server, vec!["t-old", "t-new"]);
        let patch_calls = Arc::new(AtomicUsize::new(0));

        let patches = Arc::clone(&patch_calls);
        server.route_dynamic("PATCH", "/open-apis/im/v1/messages/", move |request| {
            let call = patches.fetch_add(1, Ordering::SeqCst);
            let expected = if call == 0 { "Bearer t-old" } else { "Bearer t-new" };
            assert_eq!(request.header("authorization"), Some(expected));
            let body = if call == 0 {
                serde_json::json!({"code": 99991663, "msg": "令牌已过期或者验证不正确"})
            } else {
                serde_json::json!({"code": 0, "msg": "ok"})
            };
            crate::test_http::DynamicResponse::new(200, "application/json", body.to_string())
        });

        let client = without_env_proxy(Client::with_base_url(test_config(), server.base_url()));
        client
            .update_message("msg_1", &serde_json::json!({"elements": []}))
            .await
            .expect("the rejected token should be refetched and the PATCH retried");

        assert_eq!(
            token_calls.load(Ordering::SeqCst),
            2,
            "the rejected token must be refetched"
        );
        assert_eq!(
            patch_calls.load(Ordering::SeqCst),
            2,
            "the PATCH must be retried exactly once"
        );
    }

    /// #1133's other observed shape: the same code inside an HTTP 400 body.
    #[tokio::test]
    async fn a_rejected_token_in_an_http_400_body_is_refetched_and_retried() {
        let server = TestHttpServer::start().await;
        let token_calls = scripted_token_route(&server, vec!["t-old", "t-new"]);
        let patch_calls = Arc::new(AtomicUsize::new(0));

        let patches = Arc::clone(&patch_calls);
        server.route_dynamic("PATCH", "/open-apis/im/v1/messages/", move |request| {
            let call = patches.fetch_add(1, Ordering::SeqCst);
            let expected = if call == 0 { "Bearer t-old" } else { "Bearer t-new" };
            assert_eq!(request.header("authorization"), Some(expected));
            if call == 0 {
                crate::test_http::DynamicResponse::new(
                    400,
                    "application/json",
                    serde_json::json!({"code": 99991663, "msg": "令牌已过期或者验证不正确"}).to_string(),
                )
            } else {
                crate::test_http::DynamicResponse::new(
                    200,
                    "application/json",
                    serde_json::json!({"code": 0, "msg": "ok"}).to_string(),
                )
            }
        });

        let client = without_env_proxy(Client::with_base_url(test_config(), server.base_url()));
        client
            .update_message("msg_1", &serde_json::json!({"elements": []}))
            .await
            .expect("a 400 carrying the token-invalid code must be refetched and retried");

        assert_eq!(token_calls.load(Ordering::SeqCst), 2);
        assert_eq!(patch_calls.load(Ordering::SeqCst), 2);
    }

    /// #1133's criterion does not condition on a content type: a 2xx body that
    /// spells the code is retried even when the header does not say JSON.
    #[tokio::test]
    async fn a_rejected_token_in_a_2xx_body_is_retried_whatever_the_content_type() {
        let server = TestHttpServer::start().await;
        let token_calls = scripted_token_route(&server, vec!["t-old", "t-new"]);
        let patch_calls = Arc::new(AtomicUsize::new(0));

        let patches = Arc::clone(&patch_calls);
        server.route_dynamic("PATCH", "/open-apis/im/v1/messages/", move |request| {
            let call = patches.fetch_add(1, Ordering::SeqCst);
            let expected = if call == 0 { "Bearer t-old" } else { "Bearer t-new" };
            assert_eq!(request.header("authorization"), Some(expected));
            let body = if call == 0 {
                serde_json::json!({"code": 99991663, "msg": "令牌已过期或者验证不正确"})
            } else {
                serde_json::json!({"code": 0, "msg": "ok"})
            };
            crate::test_http::DynamicResponse::new(200, "text/plain", body.to_string())
        });

        let client = without_env_proxy(Client::with_base_url(test_config(), server.base_url()));
        client
            .update_message("msg_1", &serde_json::json!({"elements": []}))
            .await
            .expect("a 2xx token rejection is retried regardless of the content type");
        assert_eq!(token_calls.load(Ordering::SeqCst), 2);
        assert_eq!(patch_calls.load(Ordering::SeqCst), 2);
    }

    /// #1133: a second rejection is surfaced unchanged — no loop — and the cache
    /// is left empty, so the next call refetches before its first attempt.
    #[tokio::test]
    async fn a_second_token_rejection_is_surfaced_and_leaves_the_cache_empty() {
        let server = TestHttpServer::start().await;
        let token_calls = scripted_token_route(&server, vec!["t-old", "t-new", "t-newer"]);
        let patch_calls = Arc::new(AtomicUsize::new(0));

        let patches = Arc::clone(&patch_calls);
        server.route_dynamic("PATCH", "/open-apis/im/v1/messages/", move |request| {
            let call = patches.fetch_add(1, Ordering::SeqCst);
            let body = if call < 2 {
                serde_json::json!({"code": 99991663, "msg": "令牌已过期或者验证不正确"})
            } else {
                assert_eq!(request.header("authorization"), Some("Bearer t-newer"));
                serde_json::json!({"code": 0, "msg": "ok"})
            };
            crate::test_http::DynamicResponse::new(200, "application/json", body.to_string())
        });

        let client = without_env_proxy(Client::with_base_url(test_config(), server.base_url()));
        let error = client
            .update_message("msg_1", &serde_json::json!({"elements": []}))
            .await
            .expect_err("a second rejection must surface unchanged");
        assert!(
            format!("{error}").contains("99991663"),
            "unexpected error: {error}"
        );
        assert_eq!(patch_calls.load(Ordering::SeqCst), 2, "exactly one retry");
        assert_eq!(token_calls.load(Ordering::SeqCst), 2);

        client
            .update_message("msg_1", &serde_json::json!({"elements": []}))
            .await
            .expect("the next call refetches and succeeds");
        assert_eq!(
            token_calls.load(Ordering::SeqCst),
            3,
            "the surviving rejection leaves the cache empty"
        );
        assert_eq!(patch_calls.load(Ordering::SeqCst), 3);
    }

    /// #1133: a deterministic content rejection is not a token failure — no
    /// refetch, no retry.
    #[tokio::test]
    async fn a_card_content_rejection_does_not_refetch_the_token() {
        let server = TestHttpServer::start().await;
        let token_calls = scripted_token_route(&server, vec!["t-old"]);
        let patch_calls = Arc::new(AtomicUsize::new(0));

        let patches = Arc::clone(&patch_calls);
        server.route_dynamic("PATCH", "/open-apis/im/v1/messages/", move |_request| {
            patches.fetch_add(1, Ordering::SeqCst);
            crate::test_http::DynamicResponse::new(
                400,
                "application/json",
                serde_json::json!({"code": 230099, "msg": "Failed to create card content"}).to_string(),
            )
        });

        let client = without_env_proxy(Client::with_base_url(test_config(), server.base_url()));
        let error = client
            .update_message("msg_1", &serde_json::json!({"elements": []}))
            .await
            .expect_err("the content rejection must surface");
        assert!(matches!(
            error,
            crate::error::BridgeError::CardContentRejected { code: 230099, .. }
        ));
        assert_eq!(token_calls.load(Ordering::SeqCst), 1);
        assert_eq!(patch_calls.load(Ordering::SeqCst), 1);
    }

    /// #1133: the frequency limit keeps its own type and is not retried here.
    #[tokio::test]
    async fn a_rate_limit_does_not_refetch_the_token() {
        let server = TestHttpServer::start().await;
        let token_calls = scripted_token_route(&server, vec!["t-old"]);
        let patch_calls = Arc::new(AtomicUsize::new(0));

        let patches = Arc::clone(&patch_calls);
        server.route_dynamic("PATCH", "/open-apis/im/v1/messages/", move |_request| {
            patches.fetch_add(1, Ordering::SeqCst);
            crate::test_http::DynamicResponse::new(
                400,
                "application/json",
                serde_json::json!({"code": 230429, "msg": "too frequent"}).to_string(),
            )
        });

        let client = without_env_proxy(Client::with_base_url(test_config(), server.base_url()));
        let error = client
            .update_message("msg_1", &serde_json::json!({"elements": []}))
            .await
            .expect_err("the frequency limit must surface");
        assert!(matches!(
            error,
            crate::error::BridgeError::FeishuRateLimited { code: 230429, .. }
        ));
        assert_eq!(token_calls.load(Ordering::SeqCst), 1);
        assert_eq!(patch_calls.load(Ordering::SeqCst), 1);
    }

    /// #1133: `edit_message` must not read a token rejection as a benign
    /// `Refused` — it retries, and reports `Updated` when the retry lands.
    #[tokio::test]
    async fn an_edit_rejected_for_the_token_is_retried_not_reported_as_refused() {
        let server = TestHttpServer::start().await;
        let token_calls = scripted_token_route(&server, vec!["t-old", "t-new"]);
        let put_calls = Arc::new(AtomicUsize::new(0));

        let puts = Arc::clone(&put_calls);
        server.route_dynamic("PUT", "/open-apis/im/v1/messages/", move |request| {
            let call = puts.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                assert_eq!(request.header("authorization"), Some("Bearer t-old"));
                crate::test_http::DynamicResponse::new(
                    400,
                    "application/json",
                    serde_json::json!({"code": 99991663, "msg": "令牌已过期或者验证不正确"}).to_string(),
                )
            } else {
                assert_eq!(request.header("authorization"), Some("Bearer t-new"));
                crate::test_http::DynamicResponse::new(
                    200,
                    "application/json",
                    serde_json::json!({"code": 0, "msg": "ok"}).to_string(),
                )
            }
        });

        let client = without_env_proxy(Client::with_base_url(test_config(), server.base_url()));
        let outcome = client
            .edit_message("msg_1", "text", &serde_json::json!({"text": "hi"}))
            .await
            .expect("the retried edit should land");
        assert_eq!(outcome, crate::feishu::MessageEditOutcome::Updated);
        assert_eq!(put_calls.load(Ordering::SeqCst), 2);
        assert_eq!(token_calls.load(Ordering::SeqCst), 2);
    }

    /// #1133: when the refetched token is rejected too, the edit is a genuine
    /// error — never `Ok(Refused)`, which callers read as "send a fresh copy".
    #[tokio::test]
    async fn an_edit_whose_token_stays_rejected_is_an_error_not_a_refusal() {
        let server = TestHttpServer::start().await;
        let token_calls = scripted_token_route(&server, vec!["t-old", "t-new"]);
        let put_calls = Arc::new(AtomicUsize::new(0));

        let puts = Arc::clone(&put_calls);
        server.route_dynamic("PUT", "/open-apis/im/v1/messages/", move |_request| {
            puts.fetch_add(1, Ordering::SeqCst);
            crate::test_http::DynamicResponse::new(
                400,
                "application/json",
                serde_json::json!({"code": 99991663, "msg": "令牌已过期或者验证不正确"}).to_string(),
            )
        });

        let client = without_env_proxy(Client::with_base_url(test_config(), server.base_url()));
        let error = client
            .edit_message("msg_1", "text", &serde_json::json!({"text": "hi"}))
            .await
            .expect_err("a surviving token rejection must not read as Refused");
        assert!(
            matches!(error, crate::error::BridgeError::Feishu(_)),
            "unexpected outcome: {error}"
        );
        assert_eq!(put_calls.load(Ordering::SeqCst), 2);
        assert_eq!(token_calls.load(Ordering::SeqCst), 2);
    }

    /// #1133: the binary path retries a token rejection without decoding a
    /// successful image body as text.
    #[tokio::test]
    async fn a_download_rejected_for_the_token_is_retried() {
        let server = TestHttpServer::start().await;
        let token_calls = scripted_token_route(&server, vec!["t-old", "t-new"]);
        let get_calls = Arc::new(AtomicUsize::new(0));

        let gets = Arc::clone(&get_calls);
        server.route_dynamic(
            "GET",
            "/open-apis/im/v1/messages/msg_1/resources/img_1",
            move |request| {
                let call = gets.fetch_add(1, Ordering::SeqCst);
                if call == 0 {
                    assert_eq!(request.header("authorization"), Some("Bearer t-old"));
                    crate::test_http::DynamicResponse::new(
                        400,
                        "application/json",
                        serde_json::json!({"code": 99991663, "msg": "令牌已过期或者验证不正确"}).to_string(),
                    )
                } else {
                    assert_eq!(request.header("authorization"), Some("Bearer t-new"));
                    crate::test_http::DynamicResponse::new(
                        200,
                        "image/png",
                        vec![0x89, b'P', b'N', b'G', 0x00, 0xff],
                    )
                }
            },
        );

        let client = without_env_proxy(Client::with_base_url(test_config(), server.base_url()));
        let image = client
            .download_image("msg_1", "img_1")
            .await
            .expect("the retried download should land");
        assert_eq!(image.mime, "image/png");
        assert_eq!(image.data, vec![0x89, b'P', b'N', b'G', 0x00, 0xff]);
        assert_eq!(get_calls.load(Ordering::SeqCst), 2);
        assert_eq!(token_calls.load(Ordering::SeqCst), 2);
    }

    /// #1133: a successful binary body is never decoded as JSON, even when its
    /// bytes happen to spell a token error.
    #[tokio::test]
    async fn a_successful_binary_body_is_not_inspected_for_a_token_code() {
        let server = TestHttpServer::start().await;
        let token_calls = scripted_token_route(&server, vec!["t-old"]);
        let get_calls = Arc::new(AtomicUsize::new(0));
        let bytes = br#"{"code":99991663,"msg":"looks like a token error"}"#.to_vec();

        let gets = Arc::clone(&get_calls);
        let body = bytes.clone();
        server.route_dynamic(
            "GET",
            "/open-apis/im/v1/messages/msg_1/resources/img_1",
            move |_request| {
                gets.fetch_add(1, Ordering::SeqCst);
                crate::test_http::DynamicResponse::new(200, "image/png", body.clone())
            },
        );

        let client = without_env_proxy(Client::with_base_url(test_config(), server.base_url()));
        let image = client
            .download_image("msg_1", "img_1")
            .await
            .expect("the binary body is data, not a business envelope");
        assert_eq!(image.data, bytes);
        assert_eq!(
            get_calls.load(Ordering::SeqCst),
            1,
            "a 2xx binary body must not be decoded as JSON"
        );
        assert_eq!(token_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn reply_card_sends_interactive_content_and_returns_message_id() {
        let (server, client) = wire_client().await;
        server.route(
            "POST",
            "/open-apis/im/v1/messages/om_42/reply",
            200,
            r#"{"code":0,"msg":"ok","data":{"message_id":"om_reply"}}"#,
        );
        let card = serde_json::json!({"elements": [{"tag": "markdown", "content": "hi"}]});

        let id = client.reply_card("om_42", &card).await.unwrap();
        assert_eq!(id, "om_reply");

        let request = last_request(&server);
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/open-apis/im/v1/messages/om_42/reply");
        assert_eq!(request.query, "");
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
        let body = body_json(&request);
        assert_eq!(body["msg_type"], "interactive");
        assert_eq!(body["content"], card.to_string());
    }

    #[tokio::test]
    async fn send_card_carries_receive_id_type_and_receive_id() {
        let (server, client) = wire_client().await;
        server.route(
            "POST",
            "/open-apis/im/v1/messages",
            200,
            r#"{"code":0,"msg":"ok","data":{"message_id":"om_sent"}}"#,
        );
        let card = serde_json::json!({"elements": []});

        let id = client.send_card("chat_id", "oc_123", &card).await.unwrap();
        assert_eq!(id, "om_sent");

        let request = last_request(&server);
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/open-apis/im/v1/messages");
        assert_eq!(request.query_param("receive_id_type").as_deref(), Some("chat_id"));
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
        let body = body_json(&request);
        assert_eq!(body["receive_id"], "oc_123");
        assert_eq!(body["msg_type"], "interactive");
        assert_eq!(body["content"], card.to_string());
    }

    #[tokio::test]
    async fn edit_message_uses_put_and_reports_success() {
        let (server, client) = wire_client().await;
        server.route(
            "PUT",
            "/open-apis/im/v1/messages/om_rich",
            200,
            r#"{"code":0,"msg":"ok"}"#,
        );
        let content = serde_json::json!({"zh_cn":{"content":[[{"tag":"md","text":"updated"}]]}});

        assert_eq!(
            client.edit_message("om_rich", "post", &content).await.unwrap(),
            crate::feishu::MessageEditOutcome::Updated
        );
        let request = last_request(&server);
        assert_eq!(request.method, "PUT");
        assert_eq!(request.path, "/open-apis/im/v1/messages/om_rich");
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
        let body = body_json(&request);
        assert_eq!(body["msg_type"], "post");
        assert_eq!(body["content"], content.to_string());
    }

    /// Feishu's official Edit message error table documents 230072 as the
    /// exhausted 20-edit budget: https://open.feishu.cn/document/server-docs/im-v1/message/update
    #[tokio::test]
    async fn edit_message_identifies_the_documented_edit_budget_refusal() {
        let (server, client) = wire_client().await;
        server.route(
            "PUT",
            "/open-apis/im/v1/messages/om_rich",
            400,
            r#"{"code":230072,"msg":"The message has reached the number of times it can be edited."}"#,
        );
        let content = serde_json::json!({"zh_cn":{"content":[[{"tag":"md","text":"updated"}]]}});

        assert_eq!(
            client.edit_message("om_rich", "post", &content).await.unwrap(),
            crate::feishu::MessageEditOutcome::EditLimitReached
        );
        let request = last_request(&server);
        assert_eq!(request.method, "PUT");
        assert_eq!(request.path, "/open-apis/im/v1/messages/om_rich");
    }

    /// The frequency limit is its own verdict, not a plain refusal: nothing was
    /// written, so a caller may retry the identical body once the window passes
    /// (issue #1205). Feishu reports it on a 400 here.
    #[tokio::test]
    async fn edit_message_types_the_frequency_limit_230020() {
        let (server, client) = wire_client().await;
        server.route(
            "PUT",
            "/open-apis/im/v1/messages/om_rich",
            400,
            r#"{"code":230020,"msg":"This operation triggers the frequency limit."}"#,
        );
        let content = serde_json::json!({"zh_cn":{"content":[[{"tag":"md","text":"updated"}]]}});

        assert_eq!(
            client.edit_message("om_rich", "post", &content).await.unwrap(),
            crate::feishu::MessageEditOutcome::RateLimited
        );
    }

    /// The same refusal also arrives inside a 200 body, under its documented
    /// umbrella code.
    #[tokio::test]
    async fn edit_message_types_the_frequency_limit_230429_on_http_200() {
        let (server, client) = wire_client().await;
        server.route(
            "PUT",
            "/open-apis/im/v1/messages/om_rich",
            200,
            r#"{"code":230429,"msg":"This operation triggers the frequency limit."}"#,
        );
        let content = serde_json::json!({"zh_cn":{"content":[[{"tag":"md","text":"updated"}]]}});

        assert_eq!(
            client.edit_message("om_rich", "post", &content).await.unwrap(),
            crate::feishu::MessageEditOutcome::RateLimited
        );
    }

    /// The app-level limit (`99991400`) is the same non-write one layer up.
    #[tokio::test]
    async fn edit_message_types_the_app_level_frequency_limit_99991400() {
        let (server, client) = wire_client().await;
        server.route(
            "PUT",
            "/open-apis/im/v1/messages/om_rich",
            400,
            r#"{"code":99991400,"msg":"request trigger frequency limit"}"#,
        );
        let content = serde_json::json!({"zh_cn":{"content":[[{"tag":"md","text":"updated"}]]}});

        assert_eq!(
            client.edit_message("om_rich", "post", &content).await.unwrap(),
            crate::feishu::MessageEditOutcome::RateLimited
        );
    }

    /// A non-400 refusal status carrying the limit (HTTP 429) must produce the
    /// same verdict as the 400/200 shapes, not the "may have landed" error.
    #[tokio::test]
    async fn edit_message_types_the_frequency_limit_on_a_429_status() {
        let (server, client) = wire_client().await;
        server.route(
            "PUT",
            "/open-apis/im/v1/messages/om_rich",
            429,
            r#"{"code":230429,"msg":"This operation triggers the frequency limit."}"#,
        );
        let content = serde_json::json!({"zh_cn":{"content":[[{"tag":"md","text":"updated"}]]}});

        assert_eq!(
            client.edit_message("om_rich", "post", &content).await.unwrap(),
            crate::feishu::MessageEditOutcome::RateLimited
        );
    }

    #[tokio::test]
    async fn edit_message_maps_a_nonzero_business_code_on_http_200_to_refused() {
        let (server, client) = wire_client().await;
        server.route(
            "PUT",
            "/open-apis/im/v1/messages/om_rich",
            200,
            r#"{"code":230099,"msg":"business refusal"}"#,
        );

        assert_eq!(
            client
                .edit_message("om_rich", "post", &serde_json::json!({"text":"updated"}))
                .await
                .unwrap(),
            crate::feishu::MessageEditOutcome::Refused
        );
        assert_eq!(last_request(&server).method, "PUT");
    }

    #[tokio::test]
    async fn edit_message_returns_http_400_for_an_unparseable_refusal_body() {
        let (server, client) = wire_client().await;
        server.route("PUT", "/open-apis/im/v1/messages/om_rich", 400, "not json");

        let error = client
            .edit_message("om_rich", "post", &serde_json::json!({"text":"updated"}))
            .await
            .expect_err("an unparseable 400 is not a business refusal");
        assert!(
            matches!(&error, crate::error::BridgeError::FeishuHttp { status: 400, .. }),
            "the HTTP status stays typed: {error}"
        );
        assert!(
            error.to_string().contains("edit message HTTP 400"),
            "the error keeps the edit endpoint context: {error}"
        );
    }

    #[tokio::test]
    async fn send_card_with_uuid_puts_the_dedupe_key_on_the_wire() {
        let (server, client) = wire_client().await;
        server.route(
            "POST",
            "/open-apis/im/v1/messages",
            200,
            r#"{"code":0,"msg":"ok","data":{"message_id":"om_sent"}}"#,
        );
        let card = serde_json::json!({"elements": []});

        let id = client
            .send_card_with_uuid("chat_id", "oc_123", &card, "cola-sync-abc")
            .await
            .unwrap();
        assert_eq!(id, "om_sent");
        let body = body_json(&last_request(&server));
        assert_eq!(body["uuid"], "cola-sync-abc");
    }

    #[tokio::test]
    async fn reply_card_with_uuid_puts_the_dedupe_key_on_the_wire() {
        let (server, client) = wire_client().await;
        server.route(
            "POST",
            "/open-apis/im/v1/messages/om_1/reply",
            200,
            r#"{"code":0,"msg":"ok","data":{"message_id":"om_reply"}}"#,
        );
        let card = serde_json::json!({"elements": []});

        let id = client
            .reply_card_with_uuid("om_1", &card, "cola-sync-def")
            .await
            .unwrap();
        assert_eq!(id, "om_reply");
        let body = body_json(&last_request(&server));
        assert_eq!(body["uuid"], "cola-sync-def");
    }

    #[tokio::test]
    async fn send_card_maps_business_error_code() {
        let (server, client) = wire_client().await;
        // Feishu error envelopes still carry a `data` object; the client maps
        // the non-zero code to a diagnostic error.
        server.route(
            "POST",
            "/open-apis/im/v1/messages",
            200,
            r#"{"code":230001,"msg":"invalid receive_id","data":{"message_id":""}}"#,
        );

        let message = feishu_error(
            client
                .send_card("chat_id", "oc_bad", &serde_json::json!({}))
                .await
                .unwrap_err(),
        );
        assert!(
            message.contains("send card error 230001"),
            "unexpected error: {message}"
        );
        assert!(
            message.contains("invalid receive_id"),
            "unexpected error: {message}"
        );
    }

    #[tokio::test]
    async fn update_message_patches_the_card() {
        let (server, client) = wire_client().await;
        server.route(
            "PATCH",
            "/open-apis/im/v1/messages/om_42",
            200,
            r#"{"code":0,"msg":"ok"}"#,
        );
        let card = serde_json::json!({"elements": [{"tag": "markdown", "content": "updated"}]});

        client.update_message("om_42", &card).await.unwrap();

        let request = last_request(&server);
        assert_eq!(request.method, "PATCH");
        assert_eq!(request.path, "/open-apis/im/v1/messages/om_42");
        assert_eq!(request.query, "");
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
        assert_eq!(body_json(&request)["content"], card.to_string());
    }

    /// A card Feishu refuses to compile comes back as HTTP 400 with
    /// `code: 230099`. It is deterministic — resending the same JSON can never
    /// succeed — so the client maps it to a typed error the render layer can
    /// degrade instead of retrying verbatim.
    #[tokio::test]
    async fn update_message_maps_a_card_content_rejection() {
        let (server, client) = wire_client().await;
        server.route(
            "PATCH",
            "/open-apis/im/v1/messages/om_42",
            400,
            r#"{"code":230099,"msg":"Failed to create card content, ext=ErrCode: 11311; ErrPath: ROOT -> body -> elements -> [3](tag: collapsible_panel); ErrMsg: markdown content parse error; ErrorValue: markdown; "}"#,
        );
        let card = serde_json::json!({"elements": []});

        let err = client.update_message("om_42", &card).await.unwrap_err();

        assert!(
            matches!(
                err,
                crate::error::BridgeError::CardContentRejected { code: 230099, .. }
            ),
            "a 230099 rejection must be typed: {err}"
        );
    }

    /// A 2xx whose body this build cannot decode is its own error, never a
    /// refusal: Feishu may have applied the PATCH before the body broke, so the
    /// flush must not read it as proof that nothing was written (issue #1103).
    #[tokio::test]
    async fn update_message_types_a_malformed_success_body_as_a_parse_error() {
        let (server, client) = wire_client().await;
        server.route_raw(
            "PATCH",
            "/open-apis/im/v1/messages/om_42",
            200,
            "text/html",
            "<html>gateway</html>",
        );

        let err = client
            .update_message("om_42", &serde_json::json!({"elements": []}))
            .await
            .unwrap_err();

        assert!(
            matches!(err, crate::error::BridgeError::FeishuParse(_)),
            "a malformed 200 body must not read as a refusal: {err:?}"
        );
        assert!(
            !err.is_rate_limited(),
            "and is not a rate limit, so nothing may retry on it"
        );
    }

    /// The frequency limit is the other half of the same table: nothing was
    /// written, so the identical body can land later. Typed as its own refusal
    /// so the flush neither logs it as permanent nor withholds a retry (issue
    /// #1103). Feishu reports it inside a 400 body (the update window,
    /// `230020`), inside a 200 body (`230429`), and as the app-level
    /// `99991400` (`request trigger frequency limit`, issue #1201) — all must
    /// be typed.
    #[tokio::test]
    async fn update_message_types_the_frequency_limit_refusals() {
        let card = serde_json::json!({"elements": []});
        for (status, body) in [
            (
                400,
                r#"{"code":230020,"msg":"This operation triggers the frequency limit, ext=Update the single messages too frequently"}"#,
            ),
            (
                200,
                r#"{"code":230429,"msg":"This operation triggers the frequency limit."}"#,
            ),
            (
                400,
                r#"{"code":99991400,"msg":"request trigger frequency limit"}"#,
            ),
        ] {
            let (server, client) = wire_client().await;
            server.route("PATCH", "/open-apis/im/v1/messages/om_42", status, body);

            let err = client.update_message("om_42", &card).await.unwrap_err();

            assert!(
                err.is_rate_limited(),
                "a frequency-limit refusal must be typed as retryable (status {status}): {err}"
            );
            assert!(
                !matches!(err, crate::error::BridgeError::CardContentRejected { .. }),
                "a frequency limit is not a content rejection: {err}"
            );
        }
    }

    /// A transient Feishu failure keeps its HTTP status typed, so the delivery
    /// decorator can classify it as recoverable and retry (ADR-0067). The
    /// message text stays the pre-existing `"<what> HTTP <status>: <body>"`.
    #[tokio::test]
    async fn update_message_types_a_transient_http_failure() {
        let (server, client) = wire_client().await;
        server.route(
            "PATCH",
            "/open-apis/im/v1/messages/om_42",
            503,
            r#"{"code":99999,"msg":"service unavailable"}"#,
        );

        let err = client
            .update_message("om_42", &serde_json::json!({"elements": []}))
            .await
            .unwrap_err();

        assert!(
            matches!(err, crate::error::BridgeError::FeishuHttp { status: 503, .. }),
            "a 503 must carry its status: {err}"
        );
        assert!(err.is_recoverable_card_write());
        assert!(
            feishu_error(err).contains("update message HTTP 503"),
            "the diagnostic text is preserved"
        );
    }

    /// Same mapping on the send path: a rejected continuation card must be
    /// recognizable so its retry can degrade the content.
    #[tokio::test]
    async fn reply_card_maps_a_card_content_rejection() {
        let (server, client) = wire_client().await;
        server.route(
            "POST",
            "/open-apis/im/v1/messages/msg_1/reply",
            400,
            r#"{"code":230099,"msg":"Failed to create card content, ext=ErrCode: 11310; ErrMsg: card table number over limit; ErrorValue: table; "}"#,
        );
        let card = serde_json::json!({"elements": []});

        let err = client.reply_card("msg_1", &card).await.unwrap_err();

        assert!(
            matches!(
                err,
                crate::error::BridgeError::CardContentRejected { code: 230099, .. }
            ),
            "a 230099 rejection must be typed: {err}"
        );
    }

    /// A p2p Chat pins through the fixed bot feed card, PATCHing the
    /// `time_sensitive` body with the requester's open_id (ADR-0043).
    #[tokio::test]
    async fn instant_reminder_patches_the_bot_feed_card_for_p2p() {
        let (server, client) = wire_client().await;
        server.route(
            "PATCH",
            "/open-apis/im/v2/feed_cards/bot_time_sentive",
            200,
            r#"{"code":0,"msg":"success"}"#,
        );

        client
            .set_instant_reminder("oc_p2p_1", false, &["ou_requester".to_string()], true)
            .await
            .unwrap();

        let request = last_request(&server);
        assert_eq!(request.method, "PATCH");
        assert_eq!(request.path, "/open-apis/im/v2/feed_cards/bot_time_sentive");
        assert_eq!(request.query_param("user_id_type").as_deref(), Some("open_id"));
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
        assert_eq!(body_json(&request)["time_sensitive"], true);
        assert_eq!(
            body_json(&request)["user_ids"],
            serde_json::json!(["ou_requester"])
        );
    }

    /// A group Chat/Topic pins through its own chat's feed card, and a
    /// clear sends `time_sensitive: false` for the same requester.
    #[tokio::test]
    async fn instant_reminder_patches_the_group_feed_card_and_clears() {
        let (server, client) = wire_client().await;
        server.route(
            "PATCH",
            "/open-apis/im/v2/feed_cards/oc_group_1",
            200,
            r#"{"code":0,"msg":"success"}"#,
        );

        client
            .set_instant_reminder("oc_group_1", true, &["ou_requester".to_string()], true)
            .await
            .unwrap();
        client
            .set_instant_reminder("oc_group_1", true, &["ou_requester".to_string()], false)
            .await
            .unwrap();

        let cleared = last_request(&server);
        assert_eq!(cleared.method, "PATCH");
        assert_eq!(cleared.path, "/open-apis/im/v2/feed_cards/oc_group_1");
        assert_eq!(cleared.query_param("user_id_type").as_deref(), Some("open_id"));
        assert_eq!(body_json(&cleared)["time_sensitive"], false);
        assert_eq!(
            body_json(&cleared)["user_ids"],
            serde_json::json!(["ou_requester"])
        );
    }

    /// A non-zero API code (e.g. the `im:datasync.feed_card.time_sensitive:write`
    /// scope missing) is an error the bridge logs — never a success.
    #[tokio::test]
    async fn instant_reminder_maps_a_business_error_code() {
        let (server, client) = wire_client().await;
        server.route(
            "PATCH",
            "/open-apis/im/v2/feed_cards/bot_time_sentive",
            200,
            r#"{"code":99991672,"msg":"no permission"}"#,
        );

        let message = feishu_error(
            client
                .set_instant_reminder("oc_p2p_1", false, &["ou_requester".to_string()], true)
                .await
                .unwrap_err(),
        );

        assert!(
            message.contains("instant reminder error 99991672"),
            "unexpected error: {message}"
        );
        assert!(message.contains("no permission"), "unexpected error: {message}");
    }

    /// A waiting card is pinned with its message id and unpinned by the same
    /// id (the chat's pinned-message list, ADR-0043 amendment).
    #[tokio::test]
    async fn pin_posts_the_message_id_and_unpin_deletes_it() {
        let (server, client) = wire_client().await;
        server.route(
            "POST",
            "/open-apis/im/v1/pins",
            200,
            r#"{"code":0,"msg":"success"}"#,
        );
        server.route(
            "DELETE",
            "/open-apis/im/v1/pins/om_card_1",
            200,
            r#"{"code":0,"msg":"success"}"#,
        );

        client.pin_message("om_card_1").await.unwrap();
        let pinned = last_request(&server);
        assert_eq!(pinned.method, "POST");
        assert_eq!(pinned.path, "/open-apis/im/v1/pins");
        assert_eq!(pinned.header("authorization"), Some("Bearer t-abc"));
        assert_eq!(body_json(&pinned)["message_id"], "om_card_1");

        client.unpin_message("om_card_1").await.unwrap();
        let unpinned = last_request(&server);
        assert_eq!(unpinned.method, "DELETE");
        assert_eq!(unpinned.path, "/open-apis/im/v1/pins/om_card_1");
        assert_eq!(unpinned.header("authorization"), Some("Bearer t-abc"));
    }

    /// A non-zero API code (e.g. the 2200 a re-pin of an already-pinned
    /// message returns, or a missing scope) is an error the bridge logs —
    /// never a success.
    #[tokio::test]
    async fn pin_message_maps_a_business_error_code() {
        let (server, client) = wire_client().await;
        server.route(
            "POST",
            "/open-apis/im/v1/pins",
            200,
            r#"{"code":2200,"msg":"Internal Error"}"#,
        );

        let message = feishu_error(client.pin_message("om_card_1").await.unwrap_err());

        assert!(
            message.contains("pin message error 2200"),
            "unexpected error: {message}"
        );
        assert!(message.contains("Internal Error"), "unexpected error: {message}");
    }

    #[tokio::test]
    async fn reply_text_wraps_text_in_a_markdown_card() {
        let (server, client) = wire_client().await;
        server.route(
            "POST",
            "/open-apis/im/v1/messages/om_42/reply",
            200,
            r#"{"code":0,"msg":"ok","data":{"message_id":"om_reply"}}"#,
        );

        let id = client.reply_text("om_42", "hello <world>").await.unwrap();
        assert_eq!(id, "om_reply");

        let request = last_request(&server);
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/open-apis/im/v1/messages/om_42/reply");
        assert_eq!(request.query, "");
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
        assert_eq!(body_json(&request)["msg_type"], "interactive");
        let content = send_content(&request);
        assert_eq!(content["config"]["wide_screen_mode"], true);
        // The whole element, so the transport test does not probe card JSON
        // field by field; card markdown is sanitized for Feishu's dialect at
        // this one choke point (see `sanitize_markdown`).
        assert_eq!(
            content["elements"][0],
            serde_json::json!({"tag": "markdown", "content": "hello &#60;world>"}),
        );
    }

    #[tokio::test]
    async fn reply_card_in_thread_requests_a_thread_reply_and_parses_thread_id() {
        let (server, client) = wire_client().await;
        server.route(
            "POST",
            "/open-apis/im/v1/messages/om_42/reply",
            200,
            r#"{"code":0,"msg":"ok","data":{"message_id":"om_thread","thread_id":"omt_1"}}"#,
        );
        let card = serde_json::json!({"elements": []});

        let (id, thread_id) = client.reply_card_in_thread("om_42", &card).await.unwrap();
        assert_eq!(id, "om_thread");
        assert_eq!(thread_id.as_deref(), Some("omt_1"));

        let request = last_request(&server);
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/open-apis/im/v1/messages/om_42/reply");
        assert_eq!(request.query, "");
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
        let body = body_json(&request);
        assert_eq!(body["msg_type"], "interactive");
        assert_eq!(body["reply_in_thread"], true);
        assert_eq!(body["content"], card.to_string());
    }

    #[tokio::test]
    async fn reply_in_thread_without_topic_returns_none() {
        let (server, client) = wire_client().await;
        server.route(
            "POST",
            "/open-apis/im/v1/messages/om_42/reply",
            200,
            r#"{"code":0,"msg":"ok","data":{"message_id":"om_thread"}}"#,
        );

        let (id, thread_id) = client.reply_in_thread("om_42", "topic title").await.unwrap();
        assert_eq!(id, "om_thread");
        assert_eq!(thread_id, None);

        let request = last_request(&server);
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/open-apis/im/v1/messages/om_42/reply");
        assert_eq!(request.query, "");
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
        assert_eq!(body_json(&request)["msg_type"], "interactive");
        assert_eq!(body_json(&request)["reply_in_thread"], true);
        assert_eq!(send_content(&request)["elements"][0]["content"], "topic title");
    }

    #[tokio::test]
    async fn reply_completion_notice_mentions_and_escapes_the_name() {
        let (server, client) = wire_client().await;
        server.route(
            "POST",
            "/open-apis/im/v1/messages/om_42/reply",
            200,
            r#"{"code":0,"msg":"ok","data":{"message_id":"om_notice"}}"#,
        );

        let id = client
            .reply_completion_notice("om_42", "ou_1", Some("Alice <Admin>"), "任务完成")
            .await
            .unwrap();
        assert_eq!(id, "om_notice");

        let request = last_request(&server);
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/open-apis/im/v1/messages/om_42/reply");
        assert_eq!(request.query, "");
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
        assert_eq!(body_json(&request)["msg_type"], "text");
        assert_eq!(
            send_content(&request)["text"],
            "<at user_id=\"ou_1\">Alice &lt;Admin&gt;</at> 任务完成"
        );
    }

    #[tokio::test]
    async fn reply_completion_notice_without_name_is_plain_text() {
        let (server, client) = wire_client().await;
        server.route(
            "POST",
            "/open-apis/im/v1/messages/om_42/reply",
            200,
            r#"{"code":0,"msg":"ok","data":{"message_id":"om_notice"}}"#,
        );

        client
            .reply_completion_notice("om_42", "ou_1", None, "任务完成")
            .await
            .unwrap();

        let request = last_request(&server);
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/open-apis/im/v1/messages/om_42/reply");
        assert_eq!(request.query, "");
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
        assert_eq!(body_json(&request)["msg_type"], "text");
        assert_eq!(send_content(&request)["text"], "任务完成");
    }

    #[tokio::test]
    async fn list_messages_sends_the_newest_first_query_and_parses_items() {
        let (server, client) = wire_client().await;
        server.route(
            "GET",
            "/open-apis/im/v1/messages",
            200,
            serde_json::json!({
                "code": 0,
                "msg": "ok",
                "data": {
                    "items": [{
                        "message_id": "om_1",
                        "msg_type": "interactive",
                        "create_time": "1720000000000",
                        "chat_id": "oc_1",
                        "sender": {"id": "cli_bot", "sender_type": "app"},
                        "body": {"content": "card"},
                    }],
                },
            })
            .to_string(),
        );

        let messages = client.list_messages("thread", "omt_1").await.unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].message_id, "om_1");
        assert_eq!(messages[0].msg_type, "interactive");
        assert_eq!(messages[0].chat_id, "oc_1");
        assert_eq!(
            messages[0]
                .sender
                .as_ref()
                .and_then(|sender| sender.sender_type.as_deref()),
            Some("app")
        );

        let request = last_request(&server);
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/open-apis/im/v1/messages");
        assert_eq!(
            request.query_param("container_id_type").as_deref(),
            Some("thread")
        );
        assert_eq!(request.query_param("container_id").as_deref(), Some("omt_1"));
        assert_eq!(
            request.query_param("sort_type").as_deref(),
            Some("ByCreateTimeDesc")
        );
        assert_eq!(request.query_param("page_size").as_deref(), Some("50"));
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
    }

    /// A follow-reconciliation lookup asks for `user_card_content`, bounds a
    /// chat by the claim time, and pages until the marker-bearing bot card.
    #[tokio::test]
    async fn has_bot_message_with_marker_pages_user_card_content_to_the_marker() {
        use crate::test_http::MockResponse;
        let (server, client) = wire_client().await;
        server.route_sequence(
            "GET",
            "/open-apis/im/v1/messages",
            vec![
                MockResponse::json(
                    serde_json::json!({
                        "code": 0,
                        "msg": "ok",
                        "data": {
                            "has_more": true,
                            "page_token": "page-2",
                            "items": [{
                                "message_id": "om_1",
                                "msg_type": "interactive",
                                "create_time": "1700000010000",
                                "chat_id": "oc_1",
                                "sender": {"id": "cli_bot", "sender_type": "app"},
                                "body": {"content": "no marker yet"},
                            }],
                        },
                    })
                    .to_string(),
                ),
                MockResponse::json(
                    serde_json::json!({
                        "code": 0,
                        "msg": "ok",
                        "data": {
                            "has_more": false,
                            "items": [{
                                "message_id": "om_2",
                                "msg_type": "interactive",
                                "create_time": "1700000005000",
                                "chat_id": "oc_1",
                                "sender": {"id": "cli_bot", "sender_type": "app"},
                                "body": {"content": r#"{"elements":[{"value":{"follow_uuid":"cola-sync-deadbeef"}}]}"#},
                            }],
                        },
                    })
                    .to_string(),
                ),
            ],
        );

        let found = client
            .has_bot_message_with_marker("chat", "oc_1", "cola-sync-deadbeef", 1_700_000_000_000)
            .await
            .unwrap();
        assert!(found);

        let requests = server.requests();
        let list_requests: Vec<_> = requests
            .iter()
            .filter(|request| request.path == "/open-apis/im/v1/messages")
            .collect();
        assert_eq!(list_requests.len(), 2);
        let first = list_requests[0];
        assert_eq!(
            first.query_param("card_msg_content_type").as_deref(),
            Some("user_card_content")
        );
        assert_eq!(first.query_param("start_time").as_deref(), Some("1700000000"));
        assert_eq!(
            first.query_param("sort_type").as_deref(),
            Some("ByCreateTimeDesc")
        );
        assert!(first.query_param("page_token").is_none());
        assert_eq!(
            list_requests[1].query_param("page_token").as_deref(),
            Some("page-2")
        );
    }

    /// A non-bot message quoting the marker does not count, and reaching a row
    /// older than the claim stops without following `has_more`.
    #[tokio::test]
    async fn has_bot_message_with_marker_stops_at_the_claim_time() {
        let (server, client) = wire_client().await;
        server.route(
            "GET",
            "/open-apis/im/v1/messages",
            200,
            serde_json::json!({
                "code": 0,
                "msg": "ok",
                "data": {
                    "has_more": true,
                    "page_token": "unused-page",
                    "items": [
                        {
                            "message_id": "om_user",
                            "msg_type": "interactive",
                            "create_time": "1700000010000",
                            "chat_id": "oc_1",
                            "sender": {"id": "ou_1", "sender_type": "user"},
                            "body": {"content": "cola-sync-deadbeef"},
                        },
                        {
                            "message_id": "om_old",
                            "msg_type": "interactive",
                            "create_time": "1699999999000",
                            "chat_id": "oc_1",
                            "sender": {"id": "cli_bot", "sender_type": "app"},
                            "body": {"content": "older"},
                        },
                    ],
                },
            })
            .to_string(),
        );

        let found = client
            .has_bot_message_with_marker("chat", "oc_1", "cola-sync-deadbeef", 1_700_000_000_000)
            .await
            .unwrap();
        assert!(
            !found,
            "a user's quoted marker and a row older than the claim are not a delivered card"
        );
        let list_calls = server
            .requests()
            .iter()
            .filter(|request| request.path == "/open-apis/im/v1/messages")
            .count();
        assert_eq!(list_calls, 1, "the older row stops pagination");
    }

    /// A malformed cursor loop is a failed history read, never a confident
    /// "not delivered" that could post a duplicate.
    #[tokio::test]
    async fn has_bot_message_with_marker_refuses_a_repeated_page_token() {
        use crate::test_http::MockResponse;
        let (server, client) = wire_client().await;
        let page = serde_json::json!({
            "code": 0,
            "msg": "ok",
            "data": {
                "has_more": true,
                "page_token": "same-page",
                "items": [{
                    "message_id": "om_1",
                    "msg_type": "interactive",
                    "create_time": "1700000010000",
                    "chat_id": "oc_1",
                    "sender": {"id": "cli_bot", "sender_type": "app"},
                    "body": {"content": "no marker yet"},
                }],
            },
        })
        .to_string();
        server.route_sequence(
            "GET",
            "/open-apis/im/v1/messages",
            vec![MockResponse::json(page.clone()), MockResponse::json(page)],
        );

        let error = client
            .has_bot_message_with_marker("chat", "oc_1", "cola-sync-deadbeef", 1_700_000_000_000)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("repeated page_token"),
            "the repeated cursor is an error: {error}"
        );
    }

    /// A cursor cycle longer than one step (`A → B → A`) is caught too, so a
    /// stuck history read cannot stall the follow poller forever.
    #[tokio::test]
    async fn has_bot_message_with_marker_refuses_a_cycling_page_token() {
        use crate::test_http::MockResponse;
        let (server, client) = wire_client().await;
        let page = |token: &str| {
            MockResponse::json(
                serde_json::json!({
                    "code": 0,
                    "msg": "ok",
                    "data": {
                        "has_more": true,
                        "page_token": token,
                        "items": [{
                            "message_id": "om_1",
                            "msg_type": "interactive",
                            "create_time": "1700000010000",
                            "chat_id": "oc_1",
                            "sender": {"id": "cli_bot", "sender_type": "app"},
                            "body": {"content": "no marker yet"},
                        }],
                    },
                })
                .to_string(),
            )
        };
        server.route_sequence(
            "GET",
            "/open-apis/im/v1/messages",
            vec![page("cursor-a"), page("cursor-b"), page("cursor-a")],
        );

        let error = client
            .has_bot_message_with_marker("chat", "oc_1", "cola-sync-deadbeef", 1_700_000_000_000)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("repeated page_token `cursor-a`"),
            "the cycle is an error: {error}"
        );
        let list_calls = server
            .requests()
            .iter()
            .filter(|request| request.path == "/open-apis/im/v1/messages")
            .count();
        assert_eq!(list_calls, 3, "the reader stops on the repeated token");
    }

    #[tokio::test]
    async fn get_message_requests_raw_card_content_and_parses_mentions() {
        let (server, client) = wire_client().await;
        server.route(
            "GET",
            "/open-apis/im/v1/messages/om_7",
            200,
            serde_json::json!({
                "code": 0,
                "msg": "ok",
                "data": {
                    "items": [{
                        "message_id": "om_7",
                        "msg_type": "text",
                        "body": {"content": r#"{"text":"hi"}"#},
                        "mentions": [{
                            "key": "@_user_1",
                            "id": {"open_id": "ou_1"},
                            "name": "Alice",
                        }],
                    }],
                },
            })
            .to_string(),
        );

        let message = client.get_message("om_7").await.unwrap();
        assert_eq!(message.msg_type, "text");
        assert_eq!(message.content, r#"{"text":"hi"}"#);
        assert_eq!(message.mentions.len(), 1);
        // An ordinary message answers with exactly its own row (no
        // `upper_message_id` to fold in) — #1350.
        assert_eq!(message.items.len(), 1);
        assert_eq!(message.items[0].message_id, "om_7");
        assert_eq!(message.items[0].parent_id, None, "a plain text row is no reply");
        assert_eq!(message.mentions[0].name.as_deref(), Some("Alice"));
        assert_eq!(
            message.mentions[0]
                .id
                .as_ref()
                .and_then(|id| id.open_id.as_deref()),
            Some("ou_1")
        );

        let request = last_request(&server);
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/open-apis/im/v1/messages/om_7");
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
        assert_eq!(
            request.query_param("card_msg_content_type").as_deref(),
            Some("raw_card_content")
        );
    }

    /// A merged forward's `data.items` is the root plus every sub-message,
    /// linked by `upper_message_id`; the client hands all of them back in one
    /// response so the renderer can rebuild the tree (#1350).
    #[tokio::test]
    async fn get_message_keeps_every_item_of_a_merged_forward() {
        let (server, client) = wire_client().await;
        server.route(
            "GET",
            "/open-apis/im/v1/messages/om_fwd",
            200,
            serde_json::json!({
                "code": 0,
                "msg": "ok",
                "data": {
                    "items": [
                        {
                            "message_id": "om_fwd",
                            "msg_type": "merge_forward",
                            "create_time": "1720000000000",
                            "sender": {"id": "ou_root", "sender_type": "user"},
                            "body": {"content": "{}"},
                        },
                        {
                            "message_id": "om_child_1",
                            "upper_message_id": "om_fwd",
                            "msg_type": "text",
                            "create_time": "1720000001000",
                            "sender": {"id": "ou_a", "sender_type": "user"},
                            "body": {"content": r#"{"text":"第一条"}"#},
                        },
                        {
                            "message_id": "om_child_2",
                            "upper_message_id": "om_fwd",
                            "parent_id": "om_child_1",
                            "msg_type": "image",
                            "create_time": "1720000002000",
                            "sender": {"id": "cli_bot", "sender_type": "app"},
                            "body": {"content": r#"{"image_key":"img_1"}"#},
                        },
                    ],
                },
            })
            .to_string(),
        );

        let message = client.get_message("om_fwd").await.unwrap();
        assert_eq!(message.msg_type, "merge_forward");
        assert_eq!(message.content, "{}");
        assert_eq!(message.items.len(), 3);
        assert_eq!(message.items[0].message_id, "om_fwd");
        assert_eq!(message.items[0].upper_message_id, None);
        assert_eq!(message.items[0].parent_id, None, "the container is no reply");
        assert_eq!(message.items[1].upper_message_id.as_deref(), Some("om_fwd"));
        assert_eq!(message.items[1].parent_id, None, "a plain row is no reply");
        assert_eq!(message.items[1].sender_id.as_deref(), Some("ou_a"));
        assert_eq!(message.items[1].sender_type.as_deref(), Some("user"));
        assert_eq!(message.items[1].create_time, Some(1_720_000_001_000));
        assert_eq!(message.items[2].sender_type.as_deref(), Some("app"));
        assert_eq!(message.items[2].parent_id.as_deref(), Some("om_child_1"));
        assert_eq!(message.items[2].content, r#"{"image_key":"img_1"}"#);
    }

    /// The reply link is the row's `parent_id`; an empty string is the wire's
    /// way of saying none, exactly as `upper_message_id` treats it (#1360).
    #[test]
    fn fetched_item_reads_parent_id_and_treats_an_empty_string_as_none() {
        let parent = serde_json::json!({
            "message_id": "om_b",
            "parent_id": "om_a",
            "msg_type": "text",
            "body": {"content": r#"{"text":"回复"}"#},
        });
        assert_eq!(fetched_item(&parent).parent_id.as_deref(), Some("om_a"));

        let none = serde_json::json!({
            "message_id": "om_c",
            "parent_id": "",
            "msg_type": "text",
        });
        assert_eq!(fetched_item(&none).parent_id, None);
    }

    /// The reap's whole-card read (#434 acceptance feedback): `user_card_content`
    /// returns the schema-2.0 card JSON — not `raw_card_content`, whose CardKit
    /// form the PATCH API rejects — and the client hands that view back parsed.
    #[tokio::test]
    async fn get_card_view_requests_user_card_content_and_parses_the_2_0_view() {
        let (server, client) = wire_client().await;
        let view = serde_json::json!({
            "schema": "2.0",
            "config": { "wide_screen_mode": true, "streaming_mode": true },
            "header": {
                "template": "blue",
                "title": { "tag": "plain_text", "content": "✍️ responding" }
            },
            "body": { "elements": [
                { "tag": "markdown", "content": "**正文** 第一段" },
                { "tag": "button", "text": { "tag": "plain_text", "content": "重新发起" } }
            ] }
        });
        server.route(
            "GET",
            "/open-apis/im/v1/messages/om_7",
            200,
            serde_json::json!({
                "code": 0,
                "msg": "ok",
                "data": {
                    "items": [{
                        "msg_type": "interactive",
                        "body": { "content": view.to_string() },
                    }],
                },
            })
            .to_string(),
        );

        let got = client.get_card_view("om_7").await.unwrap();
        assert_eq!(got["schema"], "2.0");
        assert_eq!(got["header"]["title"]["content"], "✍️ responding");
        assert_eq!(got["body"]["elements"][0]["content"], "**正文** 第一段");
        assert_eq!(got["config"]["streaming_mode"], true);

        let request = last_request(&server);
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/open-apis/im/v1/messages/om_7");
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
        assert_eq!(
            request.query_param("card_msg_content_type").as_deref(),
            Some("user_card_content")
        );
    }

    /// A non-zero business code and a body whose `content` is not card JSON
    /// both fail the read: the reap must degrade to its bare ending, never
    /// patch an empty guess.
    #[tokio::test]
    async fn get_card_view_maps_business_errors_and_unparseable_content() {
        let (server, client) = wire_client().await;
        server.route(
            "GET",
            "/open-apis/im/v1/messages/om_gone",
            200,
            r#"{"code":230002,"msg":"message not found"}"#,
        );
        let message = feishu_error(client.get_card_view("om_gone").await.unwrap_err());
        assert!(
            message.contains("get card view error 230002") && message.contains("message not found"),
            "unexpected error: {message}"
        );

        server.route(
            "GET",
            "/open-apis/im/v1/messages/om_text",
            200,
            r#"{"code":0,"msg":"ok","data":{"items":[{"msg_type":"text","body":{"content":"hello"}}]}}"#,
        );
        let message = feishu_error(client.get_card_view("om_text").await.unwrap_err());
        assert!(
            message.contains("parse get_card_view content"),
            "unexpected error: {message}"
        );
    }

    #[tokio::test]
    async fn upload_image_posts_the_multipart_fields_and_returns_the_key() {
        let (server, client) = wire_client().await;
        server.route(
            "POST",
            "/open-apis/im/v1/images",
            200,
            r#"{"code":0,"msg":"ok","data":{"image_key":"img_v2_abc"}}"#,
        );

        assert_eq!(
            client.upload_image(b"PNGDATA", "image/png").await.unwrap(),
            "img_v2_abc"
        );

        let request = last_request(&server);
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/open-apis/im/v1/images");
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
        let content_type = request.header("content-type").unwrap_or_default();
        assert!(
            content_type.starts_with("multipart/form-data; boundary="),
            "the body must be multipart: {content_type}"
        );
        let body = &request.body;
        assert!(
            body.contains("name=\"image_type\""),
            "the image_type part is present: {body}"
        );
        assert!(body.contains("\r\n\r\nmessage\r\n"), "image_type=message: {body}");
        assert!(
            body.contains("name=\"image\""),
            "the image part is present: {body}"
        );
        assert!(
            body.contains("Content-Type: image/png"),
            "the part carries the mime: {body}"
        );
        assert!(body.contains("PNGDATA"), "the part carries the bytes: {body}");
        assert!(body.ends_with("--\r\n"), "the body closes the multipart: {body}");
    }

    /// A stalled upload must be bounded by the client's 10s request timeout,
    /// like the client's other byte-carrying call (`download_image`): otherwise
    /// the render pass and the poll loop that await it hang indefinitely on a
    /// wedged Feishu (ADR-0076). The mock server hangs for 60s under a paused
    /// clock, so the 10s timeout fires first with no wall-clock wait.
    #[tokio::test(start_paused = true)]
    async fn upload_image_gives_up_on_a_hung_server() {
        let (server, client) = wire_client().await;
        server.route_delayed(
            "POST",
            "/open-apis/im/v1/images",
            200,
            r#"{"code":0,"msg":"ok","data":{"image_key":"img_v2_abc"}}"#,
            std::time::Duration::from_secs(60),
        );

        let err = client.upload_image(b"PNGDATA", "image/png").await.unwrap_err();
        assert!(
            matches!(err, crate::error::BridgeError::Http(ref e) if e.is_timeout()),
            "the upload must time out, not hang: {err:?}"
        );
    }

    /// The upload/send timeouts start only AFTER `get_access_token` returns, so
    /// a stalled TOKEN endpoint must be bounded too (ADR-0076 review, B2):
    /// otherwise the whole upload path hangs indefinitely with no cached token,
    /// because the client has no overall request timeout. The token route hangs
    /// for 60s under a paused clock, so the 10s token timeout fires first.
    #[tokio::test(start_paused = true)]
    async fn upload_gives_up_on_a_hung_token_endpoint() {
        let server = TestHttpServer::start().await;
        server.route_delayed(
            "POST",
            TOKEN_PATH,
            200,
            r#"{"code":0,"msg":"ok","tenant_access_token":"t-abc","expire":7200}"#,
            std::time::Duration::from_secs(60),
        );
        let client = without_env_proxy(Client::with_base_url(test_config(), server.base_url()));

        let err = client.upload_image(b"PNGDATA", "image/png").await.unwrap_err();
        assert!(
            matches!(err, crate::error::BridgeError::Http(ref e) if e.is_timeout()),
            "the token fetch must time out, not hang the upload: {err:?}"
        );
    }

    #[tokio::test]
    async fn upload_image_maps_a_business_error() {
        let (server, client) = wire_client().await;
        server.route(
            "POST",
            "/open-apis/im/v1/images",
            200,
            r#"{"code":40003,"msg":"invalid image"}"#,
        );

        let message = feishu_error(client.upload_image(b"junk", "image/png").await.unwrap_err());
        assert!(
            message.contains("upload image error 40003"),
            "unexpected error: {message}"
        );
        assert!(message.contains("invalid image"), "unexpected error: {message}");
    }

    #[tokio::test]
    async fn upload_image_reports_a_missing_key() {
        let (server, client) = wire_client().await;
        server.route(
            "POST",
            "/open-apis/im/v1/images",
            200,
            r#"{"code":0,"msg":"ok","data":{}}"#,
        );

        let message = feishu_error(client.upload_image(b"PNGDATA", "image/png").await.unwrap_err());
        assert!(
            message.contains("missing image_key"),
            "unexpected error: {message}"
        );
    }

    #[tokio::test]
    async fn upload_file_posts_the_multipart_fields_and_returns_the_key() {
        let (server, client) = wire_client().await;
        server.route(
            "POST",
            "/open-apis/im/v1/files",
            200,
            r#"{"code":0,"msg":"ok","data":{"file_key":"file_v2_abc"}}"#,
        );

        assert_eq!(
            client
                .upload_file(b"%PDFDATA", "pdf", "report.pdf")
                .await
                .unwrap(),
            "file_v2_abc"
        );

        let request = last_request(&server);
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/open-apis/im/v1/files");
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
        let content_type = request.header("content-type").unwrap_or_default();
        assert!(
            content_type.starts_with("multipart/form-data; boundary="),
            "the body must be multipart: {content_type}"
        );
        let body = &request.body;
        assert!(
            body.contains("name=\"file_type\""),
            "the file_type part is present: {body}"
        );
        assert!(body.contains("\r\n\r\npdf\r\n"), "file_type=pdf: {body}");
        assert!(
            body.contains("name=\"file_name\""),
            "the file_name part is present: {body}"
        );
        assert!(body.contains("\r\n\r\nreport.pdf\r\n"), "file_name: {body}");
        assert!(
            body.contains("name=\"file\"; filename=\"report.pdf\""),
            "the file part carries the name: {body}"
        );
        assert!(body.contains("%PDFDATA"), "the part carries the bytes: {body}");
        assert!(body.ends_with("--\r\n"), "the body closes the multipart: {body}");
    }

    /// A file name carrying a quote or CRLF is sanitized before it is
    /// interpolated (#649): a raw `"` would close the quoted `filename`
    /// parameter early and a raw CRLF would forge a new header, so both are
    /// neutralized in the `file_name` field and the `filename` parameter alike.
    #[tokio::test]
    async fn upload_file_sanitizes_the_multipart_filename() {
        let (server, client) = wire_client().await;
        server.route(
            "POST",
            "/open-apis/im/v1/files",
            200,
            r#"{"code":0,"msg":"ok","data":{"file_key":"file_v2_abc"}}"#,
        );

        client
            .upload_file(b"%PDFDATA", "pdf", "ev\"il\r\nname.pdf")
            .await
            .unwrap();

        let request = last_request(&server);
        let body = &request.body;
        assert!(
            !body.contains("\r\nname.pdf"),
            "no raw CRLF is interpolated: {body}"
        );
        assert!(
            !body.contains("filename=\"ev\"il"),
            "the quoted filename is not closed early: {body}"
        );
        assert!(
            body.contains("filename=\"ev'ilname.pdf\""),
            "the quote is neutralized in the filename parameter: {body}"
        );
        assert!(
            body.contains("\r\n\r\nev'ilname.pdf\r\n"),
            "the file_name field carries the sanitized name: {body}"
        );
    }

    /// A stalled file upload is bounded by the client's 10s request timeout,
    /// like `upload_image`/`download_image`: otherwise the render pass that
    /// awaits it hangs on a wedged Feishu. The mock server hangs for 60s under
    /// a paused clock, so the 10s timeout fires first with no wall-clock wait.
    #[tokio::test(start_paused = true)]
    async fn upload_file_gives_up_on_a_hung_server() {
        let (server, client) = wire_client().await;
        server.route_delayed(
            "POST",
            "/open-apis/im/v1/files",
            200,
            r#"{"code":0,"msg":"ok","data":{"file_key":"file_v2_abc"}}"#,
            std::time::Duration::from_secs(60),
        );

        let err = client
            .upload_file(b"%PDFDATA", "pdf", "report.pdf")
            .await
            .unwrap_err();
        assert!(
            matches!(err, crate::error::BridgeError::Http(ref e) if e.is_timeout()),
            "the upload must time out, not hang: {err:?}"
        );
    }

    #[tokio::test]
    async fn upload_file_maps_a_business_error() {
        let (server, client) = wire_client().await;
        server.route(
            "POST",
            "/open-apis/im/v1/files",
            200,
            r#"{"code":40004,"msg":"invalid file"}"#,
        );

        let message = feishu_error(client.upload_file(b"junk", "stream", "blob").await.unwrap_err());
        assert!(
            message.contains("upload file error 40004"),
            "unexpected error: {message}"
        );
        assert!(message.contains("invalid file"), "unexpected error: {message}");
    }

    #[tokio::test]
    async fn upload_file_reports_a_missing_key() {
        let (server, client) = wire_client().await;
        server.route(
            "POST",
            "/open-apis/im/v1/files",
            200,
            r#"{"code":0,"msg":"ok","data":{}}"#,
        );

        let message = feishu_error(
            client
                .upload_file(b"%PDFDATA", "pdf", "report.pdf")
                .await
                .unwrap_err(),
        );
        assert!(
            message.contains("missing file_key"),
            "unexpected error: {message}"
        );
    }

    /// A File Message is a reply that OMITS `reply_in_thread`, so Feishu keeps
    /// it in the target card's own container (the Session's topic when the card
    /// is already in one, a plain reply that creates no topic otherwise —
    /// ADR-0076's amendment). The body still carries `msg_type:"file"` with
    /// `content` `{"file_key": …}`, and the response's `thread_id` is parsed.
    #[tokio::test]
    async fn reply_message_omits_reply_in_thread_and_sends_file_content() {
        let (server, client) = wire_client().await;
        server.route(
            "POST",
            "/open-apis/im/v1/messages/om_card/reply",
            200,
            r#"{"code":0,"msg":"ok","data":{"message_id":"om_file","thread_id":"omt_file"}}"#,
        );
        let content = serde_json::json!({ "file_key": "file_v2_abc" });

        let (id, thread_id) = client.reply_message("om_card", "file", &content).await.unwrap();
        assert_eq!(id, "om_file");
        assert_eq!(thread_id.as_deref(), Some("omt_file"));

        let request = last_request(&server);
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/open-apis/im/v1/messages/om_card/reply");
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
        let body = body_json(&request);
        assert_eq!(body["msg_type"], "file");
        assert!(
            body.get("reply_in_thread").is_none(),
            "the reply must omit reply_in_thread so Feishu uses the card's own container: {body}"
        );
        assert_eq!(send_content(&request)["file_key"], "file_v2_abc");
    }

    #[tokio::test]
    async fn reply_message_maps_a_business_error() {
        let (server, client) = wire_client().await;
        server.route(
            "POST",
            "/open-apis/im/v1/messages/om_card/reply",
            200,
            r#"{"code":230002,"msg":"file key invalid","data":{"message_id":""}}"#,
        );

        let message = feishu_error(
            client
                .reply_message("om_card", "file", &serde_json::json!({}))
                .await
                .unwrap_err(),
        );
        assert!(
            message.contains("reply message error 230002"),
            "unexpected error: {message}"
        );
        assert!(
            message.contains("file key invalid"),
            "unexpected error: {message}"
        );
    }

    /// A stalled File Message send is bounded by the client's 10s request
    /// timeout, like the other byte-carrying calls: the render pass awaits it
    /// before the card can render, so a hung request must never block the card
    /// (ADR-0076, #649). The mock server hangs for 60s under a paused clock, so
    /// the 10s timeout fires first with no wall-clock wait.
    #[tokio::test(start_paused = true)]
    async fn reply_message_gives_up_on_a_hung_server() {
        let (server, client) = wire_client().await;
        server.route_delayed(
            "POST",
            "/open-apis/im/v1/messages/om_card/reply",
            200,
            r#"{"code":0,"msg":"ok","data":{"message_id":"om_file","thread_id":"omt_file"}}"#,
            std::time::Duration::from_secs(60),
        );

        let err = client
            .reply_message(
                "om_card",
                "file",
                &serde_json::json!({ "file_key": "file_v2_abc" }),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, crate::error::BridgeError::Http(ref e) if e.is_timeout()),
            "the send must time out, not hang: {err:?}"
        );
    }

    #[tokio::test]
    async fn download_image_passes_through_bytes_and_content_type() {
        let (server, client) = wire_client().await;
        server.route_raw(
            "GET",
            "/open-apis/im/v1/messages/om_7/resources/img_1",
            200,
            "image/png",
            b"PNGDATA".to_vec(),
        );

        let image = client.download_image("om_7", "img_1").await.unwrap();
        assert_eq!(image.mime, "image/png");
        assert_eq!(image.data, b"PNGDATA");

        let request = last_request(&server);
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/open-apis/im/v1/messages/om_7/resources/img_1");
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
        assert_eq!(request.query_param("type").as_deref(), Some("image"));
    }

    #[tokio::test]
    async fn download_image_maps_http_error() {
        let (server, client) = wire_client().await;
        server.route_raw(
            "GET",
            "/open-apis/im/v1/messages/om_7/resources/img_1",
            500,
            "text/plain",
            "boom",
        );

        let message = feishu_error(client.download_image("om_7", "img_1").await.unwrap_err());
        assert!(
            message.contains("download image failed"),
            "unexpected error: {message}"
        );
        assert!(message.contains("500"), "unexpected error: {message}");
        assert!(message.contains("boom"), "unexpected error: {message}");
    }

    /// A file download uses the `type=file` resource and carries the bytes, the
    /// declared content type and the caller's display name (ADR-0076's inbound
    /// amendment).
    #[tokio::test]
    async fn download_file_passes_through_bytes_content_type_and_name() {
        let (server, client) = wire_client().await;
        server.route_raw(
            "GET",
            "/open-apis/im/v1/messages/om_7/resources/file_1",
            200,
            "application/pdf",
            b"%PDF-1.7".to_vec(),
        );

        let file = client
            .download_file("om_7", "file_1", "P3173R0.pdf")
            .await
            .unwrap();
        assert_eq!(file.mime, "application/pdf");
        assert_eq!(file.name, "P3173R0.pdf");
        assert_eq!(file.data, b"%PDF-1.7");

        let request = last_request(&server);
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/open-apis/im/v1/messages/om_7/resources/file_1");
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
        assert_eq!(request.query_param("type").as_deref(), Some("file"));
    }

    /// The declared type may be the generic `application/octet-stream` — the
    /// live question — and the classifier derives the real mime from the name
    /// then. The download must pass it through untouched.
    #[tokio::test]
    async fn download_file_passes_a_generic_content_type_through() {
        let (server, client) = wire_client().await;
        server.route_raw(
            "GET",
            "/open-apis/im/v1/messages/om_8/resources/file_9",
            200,
            "application/octet-stream",
            b"# notes".to_vec(),
        );

        let file = client.download_file("om_8", "file_9", "notes.md").await.unwrap();
        assert_eq!(file.mime, "application/octet-stream");
        assert_eq!(file.data, b"# notes");
    }

    #[tokio::test]
    async fn download_file_maps_http_error() {
        let (server, client) = wire_client().await;
        server.route_raw(
            "GET",
            "/open-apis/im/v1/messages/om_7/resources/file_1",
            404,
            "text/plain",
            "gone",
        );

        let message = feishu_error(client.download_file("om_7", "file_1", "a.pdf").await.unwrap_err());
        assert!(
            message.contains("download file failed"),
            "unexpected error: {message}"
        );
        assert!(message.contains("404"), "unexpected error: {message}");
    }

    #[tokio::test]
    async fn user_name_reads_the_nested_name() {
        let (server, client) = wire_client().await;
        server.route(
            "GET",
            "/open-apis/contact/v3/users/ou_1",
            200,
            r#"{"code":0,"msg":"ok","data":{"user":{"name":"Alice"}}}"#,
        );

        assert_eq!(client.user_name("ou_1").await.unwrap().as_deref(), Some("Alice"));

        let request = last_request(&server);
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/open-apis/contact/v3/users/ou_1");
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
        assert_eq!(request.query_param("user_id_type").as_deref(), Some("open_id"));
    }

    #[tokio::test]
    async fn user_name_degrades_to_none_on_business_error() {
        let (server, client) = wire_client().await;
        server.route(
            "GET",
            "/open-apis/contact/v3/users/ou_1",
            200,
            r#"{"code":99991,"msg":"no permission"}"#,
        );

        assert_eq!(client.user_name("ou_1").await.unwrap(), None);
    }

    #[tokio::test]
    async fn chat_name_reads_the_name() {
        let (server, client) = wire_client().await;
        server.route(
            "GET",
            "/open-apis/im/v1/chats/oc_1",
            200,
            r#"{"code":0,"msg":"ok","data":{"name":"Team"}}"#,
        );

        assert_eq!(client.chat_name("oc_1").await.unwrap().as_deref(), Some("Team"));

        let request = last_request(&server);
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/open-apis/im/v1/chats/oc_1");
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
        assert_eq!(request.query, "");
    }

    #[tokio::test]
    async fn chat_name_degrades_to_none_on_business_error() {
        let (server, client) = wire_client().await;
        server.route(
            "GET",
            "/open-apis/im/v1/chats/oc_1",
            200,
            r#"{"code":99991,"msg":"no permission"}"#,
        );

        assert_eq!(client.chat_name("oc_1").await.unwrap(), None);
    }

    #[tokio::test]
    async fn bot_open_id_reads_bot_open_id() {
        let (server, client) = wire_client().await;
        server.route(
            "GET",
            "/open-apis/bot/v3/info",
            200,
            r#"{"code":0,"msg":"ok","bot":{"open_id":"ou_bot"}}"#,
        );

        assert_eq!(client.bot_open_id().await.unwrap(), "ou_bot");

        let request = last_request(&server);
        assert_eq!(request.path, "/open-apis/bot/v3/info");
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
    }

    #[tokio::test]
    async fn bot_open_id_maps_business_error() {
        let (server, client) = wire_client().await;
        server.route(
            "GET",
            "/open-apis/bot/v3/info",
            200,
            r#"{"code":10002,"msg":"bad credentials"}"#,
        );

        let message = feishu_error(client.bot_open_id().await.unwrap_err());
        assert!(
            message.contains("bot info error 10002"),
            "unexpected error: {message}"
        );
    }

    #[tokio::test]
    async fn get_ws_endpoint_posts_credentials_and_returns_url() {
        let server = TestHttpServer::start().await;
        server.route(
            "POST",
            "/callback/ws/endpoint",
            200,
            r#"{"code":0,"msg":"ok","data":{"URL":"wss://ws.example"}}"#,
        );
        let client = without_env_proxy(Client::with_base_url(test_config(), server.base_url()));

        assert_eq!(client.get_ws_endpoint().await.unwrap(), "wss://ws.example");

        let request = last_request(&server);
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/callback/ws/endpoint");
        let body = body_json(&request);
        assert_eq!(body["AppID"], "cli_test");
        assert_eq!(body["AppSecret"], "secret_test");
    }

    #[tokio::test]
    async fn get_ws_endpoint_maps_business_error() {
        let server = TestHttpServer::start().await;
        server.route(
            "POST",
            "/callback/ws/endpoint",
            200,
            r#"{"code":1,"msg":"nope","data":{"URL":""}}"#,
        );
        let client = without_env_proxy(Client::with_base_url(test_config(), server.base_url()));

        let message = feishu_error(client.get_ws_endpoint().await.unwrap_err());
        assert!(
            message.contains("ws endpoint error 1"),
            "unexpected error: {message}"
        );
    }

    #[tokio::test]
    async fn reply_card_reports_an_html_error_page() {
        let (server, client) = wire_client().await;
        server.route_raw(
            "POST",
            "/open-apis/im/v1/messages/om_42/reply",
            403,
            "text/html",
            "<html>blocked by proxy</html>",
        );

        let message = feishu_error(
            client
                .reply_card("om_42", &serde_json::json!({}))
                .await
                .unwrap_err(),
        );
        assert!(
            message.contains("reply card HTTP 403"),
            "unexpected error: {message}"
        );
        assert!(
            message.contains("blocked by proxy"),
            "unexpected error: {message}"
        );
    }

    #[tokio::test]
    async fn reply_card_reports_http_5xx() {
        let (server, client) = wire_client().await;
        server.route(
            "POST",
            "/open-apis/im/v1/messages/om_42/reply",
            500,
            r#"{"code":-1,"msg":"server exploded"}"#,
        );

        let message = feishu_error(
            client
                .reply_card("om_42", &serde_json::json!({}))
                .await
                .unwrap_err(),
        );
        assert!(
            message.contains("reply card HTTP 500"),
            "unexpected error: {message}"
        );
        assert!(message.contains("server exploded"), "unexpected error: {message}");
    }

    #[tokio::test]
    async fn reply_card_reports_a_non_json_success_body_as_a_parse_error() {
        let (server, client) = wire_client().await;
        server.route_raw(
            "POST",
            "/open-apis/im/v1/messages/om_42/reply",
            200,
            "text/html",
            "<html>nope</html>",
        );

        let message = feishu_error(
            client
                .reply_card("om_42", &serde_json::json!({}))
                .await
                .unwrap_err(),
        );

        assert!(
            message.contains("parse reply card response"),
            "unexpected error: {message}"
        );
        assert!(message.contains("nope"), "unexpected error: {message}");
    }

    #[tokio::test]
    async fn token_endpoint_non_json_body_is_a_parse_error() {
        let server = TestHttpServer::start().await;
        server.route_raw("POST", TOKEN_PATH, 200, "text/html", "<html>nope</html>");
        let client = without_env_proxy(Client::with_base_url(test_config(), server.base_url()));

        let message = feishu_error(client.get_access_token().await.unwrap_err());
        assert!(
            message.contains("parse token response"),
            "unexpected error: {message}"
        );
    }

    #[tokio::test]
    async fn send_card_maps_5xx_to_a_diagnostic_error_even_with_a_valid_body() {
        let (server, client) = wire_client().await;
        // A success-shaped body must not rescue a 5xx.
        server.route(
            "POST",
            "/open-apis/im/v1/messages",
            500,
            r#"{"code":0,"msg":"gateway ok?","data":{"message_id":"om_x"}}"#,
        );

        let message = feishu_error(
            client
                .send_card("chat_id", "oc_123", &serde_json::json!({}))
                .await
                .unwrap_err(),
        );

        assert!(message.contains("send card HTTP 500"), "unexpected: {message}");
        assert!(message.contains("gateway ok?"), "unexpected: {message}");
        let request = last_request(&server);
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/open-apis/im/v1/messages");
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
    }

    #[tokio::test]
    async fn reply_text_maps_5xx_to_a_diagnostic_error() {
        let (server, client) = wire_client().await;
        server.route_raw(
            "POST",
            "/open-apis/im/v1/messages/om_42/reply",
            500,
            "text/html",
            "<html>boom</html>",
        );

        let message = feishu_error(client.reply_text("om_42", "hi").await.unwrap_err());

        assert!(message.contains("reply text HTTP 500"), "unexpected: {message}");
        assert!(message.contains("boom"), "unexpected: {message}");
        let request = last_request(&server);
        assert_eq!(request.path, "/open-apis/im/v1/messages/om_42/reply");
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
    }

    #[tokio::test]
    async fn reply_card_in_thread_maps_5xx_to_a_diagnostic_error() {
        let (server, client) = wire_client().await;
        server.route(
            "POST",
            "/open-apis/im/v1/messages/om_42/reply",
            503,
            r#"{"code":0,"msg":"upstream"}"#,
        );

        let message = feishu_error(
            client
                .reply_card_in_thread("om_42", &serde_json::json!({}))
                .await
                .unwrap_err(),
        );

        assert!(
            message.contains("reply card in thread HTTP 503"),
            "unexpected: {message}"
        );
        assert!(message.contains("upstream"), "unexpected: {message}");
        let request = last_request(&server);
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/open-apis/im/v1/messages/om_42/reply");
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
    }

    #[tokio::test]
    async fn reply_completion_notice_maps_5xx_to_a_diagnostic_error() {
        let (server, client) = wire_client().await;
        server.route(
            "POST",
            "/open-apis/im/v1/messages/om_42/reply",
            502,
            r#"{"code":0,"msg":"bad gateway"}"#,
        );

        let message = feishu_error(
            client
                .reply_completion_notice("om_42", "ou_1", None, "任务完成")
                .await
                .unwrap_err(),
        );

        assert!(
            message.contains("reply completion notice HTTP 502"),
            "unexpected: {message}"
        );
        assert!(message.contains("bad gateway"), "unexpected: {message}");
        let request = last_request(&server);
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/open-apis/im/v1/messages/om_42/reply");
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
    }

    #[tokio::test]
    async fn update_message_maps_a_non_json_error_page_to_a_diagnostic_error() {
        let (server, client) = wire_client().await;
        server.route_raw(
            "PATCH",
            "/open-apis/im/v1/messages/om_42",
            403,
            "text/html",
            "<html>blocked by proxy</html>",
        );

        let message = feishu_error(
            client
                .update_message("om_42", &serde_json::json!({}))
                .await
                .unwrap_err(),
        );

        assert!(
            message.contains("update message HTTP 403"),
            "unexpected: {message}"
        );
        assert!(message.contains("blocked by proxy"), "unexpected: {message}");
        let request = last_request(&server);
        assert_eq!(request.method, "PATCH");
        assert_eq!(request.path, "/open-apis/im/v1/messages/om_42");
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
    }

    #[tokio::test]
    async fn list_messages_maps_5xx_to_a_diagnostic_error_with_the_body() {
        let (server, client) = wire_client().await;
        server.route(
            "GET",
            "/open-apis/im/v1/messages",
            500,
            r#"{"code":-1,"msg":"store down"}"#,
        );

        let message = feishu_error(client.list_messages("thread", "omt_1").await.unwrap_err());

        assert!(
            message.contains("list messages HTTP 500"),
            "unexpected: {message}"
        );
        assert!(message.contains("store down"), "unexpected: {message}");
        let request = last_request(&server);
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/open-apis/im/v1/messages");
        assert_eq!(request.header("authorization"), Some("Bearer t-abc"));
    }

    #[tokio::test]
    async fn success_bodies_that_are_not_json_are_parse_errors() {
        let (server, client) = wire_client().await;
        let html = "<html>not json</html>";
        server.route_raw("POST", "/open-apis/im/v1/messages", 200, "text/html", html);
        server.route_raw(
            "POST",
            "/open-apis/im/v1/messages/om_42/reply",
            200,
            "text/html",
            html,
        );
        server.route_raw("PATCH", "/open-apis/im/v1/messages/om_42", 200, "text/html", html);
        server.route_raw("GET", "/open-apis/im/v1/messages", 200, "text/html", html);
        let card = serde_json::json!({});

        let cases = [
            (
                "parse send card response",
                feishu_error(client.send_card("chat_id", "oc_1", &card).await.unwrap_err()),
            ),
            (
                "parse reply text response",
                feishu_error(client.reply_text("om_42", "hi").await.unwrap_err()),
            ),
            (
                "parse reply card in thread response",
                feishu_error(client.reply_card_in_thread("om_42", &card).await.unwrap_err()),
            ),
            (
                "parse reply completion notice response",
                feishu_error(
                    client
                        .reply_completion_notice("om_42", "ou_1", None, "hi")
                        .await
                        .unwrap_err(),
                ),
            ),
            (
                "parse update message response",
                feishu_error(client.update_message("om_42", &card).await.unwrap_err()),
            ),
            (
                "parse list messages response",
                feishu_error(client.list_messages("thread", "omt_1").await.unwrap_err()),
            ),
        ];
        for (needle, message) in cases {
            assert!(message.contains(needle), "expected {needle:?} in: {message}");
            assert!(
                message.contains("not json"),
                "expected body snippet in: {message}"
            );
        }
        assert_eq!(server.request_count(), 7, "token plus one request per method");
    }

    #[tokio::test]
    async fn a_5xx_is_never_success_even_with_a_valid_body() {
        let (server, client) = wire_client().await;
        server.route(
            "GET",
            "/open-apis/bot/v3/info",
            500,
            r#"{"code":0,"msg":"ok","bot":{"open_id":"ou_bot"}}"#,
        );
        server.route(
            "POST",
            "/callback/ws/endpoint",
            500,
            r#"{"code":0,"msg":"ok","data":{"URL":"wss://ws.example"}}"#,
        );
        server.route(
            "GET",
            "/open-apis/contact/v3/users/ou_1",
            500,
            r#"{"code":0,"msg":"ok","data":{"user":{"name":"Alice"}}}"#,
        );
        server.route(
            "GET",
            "/open-apis/im/v1/chats/oc_1",
            500,
            r#"{"code":0,"msg":"ok","data":{"name":"Team"}}"#,
        );
        server.route(
            "GET",
            "/open-apis/im/v1/messages/om_7",
            500,
            r#"{"code":0,"msg":"ok","data":{"items":[{"msg_type":"text","body":{"content":"{}"}}]}}"#,
        );

        let cases = [
            ("bot info", feishu_error(client.bot_open_id().await.unwrap_err())),
            (
                "ws endpoint",
                feishu_error(client.get_ws_endpoint().await.unwrap_err()),
            ),
            (
                "user info",
                feishu_error(client.user_name("ou_1").await.unwrap_err()),
            ),
            (
                "chat info",
                feishu_error(client.chat_name("oc_1").await.unwrap_err()),
            ),
            (
                "get message",
                feishu_error(client.get_message("om_7").await.unwrap_err()),
            ),
        ];
        for (label, message) in cases {
            assert!(
                message.contains(&format!("{label} HTTP 500")),
                "case {label}: {message}"
            );
        }
        assert_eq!(server.request_count(), 6, "token plus one request per method");
    }

    #[tokio::test]
    async fn body_inspecting_methods_report_non_json_bodies_as_parse_errors() {
        let (server, client) = wire_client().await;
        let html = "<html>nope</html>";
        server.route_raw("GET", "/open-apis/bot/v3/info", 200, "text/html", html);
        server.route_raw("POST", "/callback/ws/endpoint", 200, "text/html", html);
        server.route_raw("GET", "/open-apis/contact/v3/users/ou_1", 200, "text/html", html);
        server.route_raw("GET", "/open-apis/im/v1/chats/oc_1", 200, "text/html", html);
        server.route_raw("GET", "/open-apis/im/v1/messages/om_7", 200, "text/html", html);

        let cases = [
            (
                "parse bot info",
                feishu_error(client.bot_open_id().await.unwrap_err()),
            ),
            (
                "parse ws endpoint",
                feishu_error(client.get_ws_endpoint().await.unwrap_err()),
            ),
            (
                "parse user info",
                feishu_error(client.user_name("ou_1").await.unwrap_err()),
            ),
            (
                "parse chat info",
                feishu_error(client.chat_name("oc_1").await.unwrap_err()),
            ),
            (
                "parse get_message",
                feishu_error(client.get_message("om_7").await.unwrap_err()),
            ),
        ];
        for (needle, message) in cases {
            assert!(message.contains(needle), "expected {needle:?} in: {message}");
            assert!(message.contains("nope"), "expected body snippet in: {message}");
        }
        assert_eq!(server.request_count(), 6, "token plus one request per method");
    }
}
