//! Feishu OAuth 2.0 Device Flow app registration adapter.
//!
//! Network I/O is behind [`DeviceFlowTransport`] so tests drive a fake
//! transport; this module never touches the filesystem or writes credentials.

#![allow(dead_code)] // consumed by the setup command (#1387)

use std::fmt;
use std::io::Write;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use url::Url;

use crate::feishu::manifest;

pub(crate) const DEFAULT_FEISHU_ACCOUNTS_DOMAIN: &str = "https://accounts.feishu.cn";
pub(crate) const DEFAULT_LARK_ACCOUNTS_DOMAIN: &str = "https://accounts.larksuite.com";
pub(crate) const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(5);
pub(crate) const DEFAULT_EXPIRES_IN: Duration = Duration::from_secs(600);
const REGISTRATION_PATH: &str = "/oauth/v1/app/registration";
const DEFAULT_SOURCE: &str = "cola";
const DEFAULT_APP_NAME: &str = "cola";
const SLOW_DOWN_STEP: Duration = Duration::from_secs(5);
const MANAGED_QUERY_KEYS: &[&str] = &["from", "tp", "source", "name", "addons", "createOnly", "clientID"];
const REDACTED: &str = "<redacted>";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DeviceFlowError {
    InvalidRequest(String),
    InvalidResponse(String),
    Transport(String),
    AccessDenied { description: String },
    ExpiredToken { description: String },
    Unknown { code: String, description: String },
}

impl fmt::Display for DeviceFlowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest(detail) => write!(f, "registration request invalid: {detail}"),
            Self::InvalidResponse(detail) => write!(f, "registration response invalid: {detail}"),
            Self::Transport(detail) => write!(f, "registration transport error: {detail}"),
            Self::AccessDenied { description } => write!(f, "registration access denied: {description}"),
            Self::ExpiredToken { description } => write!(f, "registration expired: {description}"),
            Self::Unknown { code, description } => write!(f, "registration error {code}: {description}"),
        }
    }
}

impl std::error::Error for DeviceFlowError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DeviceFlowMode {
    Create,
    Update {
        app_id: String,
    },
    /// Neither `createOnly` nor `clientID`: the landing page offers both
    /// creating a new app and selecting an existing app the user can manage.
    Choose,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DeviceFlowOptions {
    pub mode: DeviceFlowMode,
    pub app_name: Option<String>,
    pub addons: Option<Value>,
    pub source: String,
    pub accounts_domain: String,
    pub lark_accounts_domain: String,
}

impl DeviceFlowOptions {
    pub(crate) fn create() -> Self {
        Self {
            mode: DeviceFlowMode::Create,
            app_name: Some(DEFAULT_APP_NAME.to_string()),
            addons: Some(manifest::addons_json()),
            source: DEFAULT_SOURCE.to_string(),
            accounts_domain: DEFAULT_FEISHU_ACCOUNTS_DOMAIN.to_string(),
            lark_accounts_domain: DEFAULT_LARK_ACCOUNTS_DOMAIN.to_string(),
        }
    }

    pub(crate) fn update(app_id: impl Into<String>) -> Self {
        Self {
            mode: DeviceFlowMode::Update {
                app_id: app_id.into(),
            },
            ..Self::create()
        }
    }

    pub(crate) fn choose() -> Self {
        Self {
            mode: DeviceFlowMode::Choose,
            ..Self::create()
        }
    }

    pub(crate) fn with_name(mut self, name: impl Into<String>) -> Self {
        self.app_name = Some(name.into());
        self
    }

    pub(crate) fn with_addons(mut self, addons: Option<Value>) -> Self {
        self.addons = addons;
        self
    }

    pub(crate) fn with_source(mut self, source: impl Into<String>) -> Self {
        self.source = source.into();
        self
    }

    pub(crate) fn with_domains(
        mut self,
        accounts_domain: impl Into<String>,
        lark_domain: impl Into<String>,
    ) -> Self {
        self.accounts_domain = accounts_domain.into();
        self.lark_accounts_domain = lark_domain.into();
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FormReply {
    pub status: u16,
    pub body: String,
}

#[async_trait]
pub(crate) trait DeviceFlowTransport: Send + Sync {
    async fn post_form(&self, url: &str, form: &[(&str, &str)]) -> Result<FormReply, DeviceFlowError>;
}

pub(crate) struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    pub(crate) fn new() -> Result<Self, DeviceFlowError> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|error| DeviceFlowError::Transport(error.to_string()))?;
        Ok(Self { client })
    }
}

#[async_trait]
impl DeviceFlowTransport for ReqwestTransport {
    async fn post_form(&self, url: &str, form: &[(&str, &str)]) -> Result<FormReply, DeviceFlowError> {
        let encoded = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form)
            .finish();
        let response = self
            .client
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(encoded)
            .send()
            .await
            .map_err(|error| DeviceFlowError::Transport(error.to_string()))?;
        let status = response.status().as_u16();
        let body = response
            .text()
            .await
            .map_err(|error| DeviceFlowError::Transport(error.to_string()))?;
        Ok(FormReply { status, body })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UserInfo {
    pub open_id: Option<String>,
    pub tenant_brand: Option<String>,
}

pub(crate) struct AppCredentials {
    pub client_id: String,
    pub client_secret: String,
    pub user_info: Option<UserInfo>,
}

impl fmt::Debug for AppCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppCredentials")
            .field("client_id", &self.client_id)
            .field("client_secret", &"<redacted>")
            .field("user_info", &self.user_info)
            .finish()
    }
}

pub(crate) struct DeviceFlow {
    device_code: String,
    verification_url: String,
    interval: Duration,
    expires_in: Duration,
    deadline: tokio::time::Instant,
    poll_domain: String,
    lark_domain: String,
    switched_to_lark: bool,
    redacted_secrets: Vec<String>,
}

impl fmt::Debug for DeviceFlow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceFlow")
            .field("device_code", &"<redacted>")
            .field("verification_url", &self.verification_url)
            .field("interval", &self.interval)
            .field("expires_in", &self.expires_in)
            .field("poll_domain", &self.poll_domain)
            .field("switched_to_lark", &self.switched_to_lark)
            .finish()
    }
}

#[derive(Deserialize)]
struct BeginResponseJson {
    #[serde(default)]
    error: String,
    #[serde(default)]
    error_description: String,
    #[serde(default)]
    device_code: String,
    #[serde(default)]
    client_secret: Option<String>,
    #[serde(default)]
    verification_uri_complete: String,
    #[serde(default)]
    interval: Option<i64>,
    #[serde(default)]
    expires_in: Option<i64>,
    #[serde(default)]
    expire_in: Option<i64>,
}

#[derive(Deserialize)]
struct PollResponseJson {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    client_secret: Option<String>,
    #[serde(default)]
    user_info: Option<UserInfoJson>,
}

#[derive(Deserialize)]
struct UserInfoJson {
    #[serde(default)]
    open_id: Option<String>,
    #[serde(default)]
    tenant_brand: Option<String>,
}

impl DeviceFlow {
    pub(crate) async fn begin(
        transport: &dyn DeviceFlowTransport,
        options: DeviceFlowOptions,
    ) -> Result<Self, DeviceFlowError> {
        validate_options(&options)?;
        let begin_url = endpoint_url(&options.accounts_domain);
        let form = [
            ("action", "begin"),
            ("archetype", "PersonalAgent"),
            ("auth_method", "client_secret"),
            ("request_user_info", "open_id tenant_brand"),
        ];
        let reply = transport.post_form(&begin_url, &form).await?;
        let parsed: BeginResponseJson = parse_json(&reply, "begin")?;
        let begin_secrets = |parsed: &BeginResponseJson| {
            let mut secrets = Vec::new();
            if !parsed.device_code.is_empty() {
                secrets.push(parsed.device_code.clone());
            }
            if let Some(secret) = parsed
                .client_secret
                .as_deref()
                .filter(|secret| !secret.is_empty())
            {
                secrets.push(secret.to_string());
            }
            secrets
        };
        if !parsed.error.is_empty() {
            let secrets = begin_secrets(&parsed);
            return Err(classify_error(&parsed.error, &parsed.error_description, &secrets));
        }
        if parsed.device_code.is_empty() {
            return Err(DeviceFlowError::InvalidResponse(
                "device_code is empty".to_string(),
            ));
        }
        if parsed.verification_uri_complete.is_empty() {
            return Err(DeviceFlowError::InvalidResponse(
                "verification_uri_complete is empty".to_string(),
            ));
        }
        let interval = match parsed.interval {
            None => DEFAULT_POLL_INTERVAL,
            Some(seconds) => timing_secs(seconds, "interval")?,
        };
        let expires_in = match parsed.expires_in {
            Some(seconds) => timing_secs(seconds, "expires_in")?,
            None => match parsed.expire_in {
                Some(seconds) => timing_secs(seconds, "expire_in")?,
                None => DEFAULT_EXPIRES_IN,
            },
        };
        let verification_url = build_verification_url(&parsed.verification_uri_complete, &options)?;
        let redacted_secrets = begin_secrets(&parsed);
        let deadline = tokio::time::Instant::now()
            .checked_add(expires_in)
            .ok_or_else(|| DeviceFlowError::InvalidResponse("expiry is too large".to_string()))?;
        Ok(Self {
            device_code: parsed.device_code,
            verification_url,
            interval,
            expires_in,
            deadline,
            poll_domain: options.accounts_domain.trim_end_matches('/').to_string(),
            lark_domain: options.lark_accounts_domain.trim_end_matches('/').to_string(),
            switched_to_lark: false,
            redacted_secrets,
        })
    }

    pub(crate) fn verification_url(&self) -> &str {
        &self.verification_url
    }

    pub(crate) fn interval(&self) -> Duration {
        self.interval
    }

    pub(crate) fn expires_in(&self) -> Duration {
        self.expires_in
    }

    pub(crate) async fn wait(
        &mut self,
        transport: &dyn DeviceFlowTransport,
    ) -> Result<AppCredentials, DeviceFlowError> {
        let deadline = self.deadline;
        let mut wait_before_poll = Duration::ZERO;
        loop {
            if !wait_before_poll.is_zero() {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if wait_before_poll >= remaining {
                    tokio::time::sleep(remaining).await;
                    return Err(DeviceFlowError::ExpiredToken {
                        description: "registration expired".to_string(),
                    });
                }
                tokio::time::sleep(wait_before_poll).await;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(DeviceFlowError::ExpiredToken {
                    description: "registration expired".to_string(),
                });
            }
            let poll_url = endpoint_url(&self.poll_domain);
            let form = [("action", "poll"), ("device_code", self.device_code.as_str())];
            let reply = match tokio::time::timeout(remaining, transport.post_form(&poll_url, &form)).await {
                Ok(Ok(reply)) => reply,
                Ok(Err(error)) => {
                    let secrets = self.redaction_values();
                    return Err(sanitize_error(error, &secrets));
                }
                Err(_) => {
                    return Err(DeviceFlowError::ExpiredToken {
                        description: "registration expired".to_string(),
                    });
                }
            };
            let parsed: PollResponseJson = parse_json(&reply, "poll")?;
            let observed_secret = parsed
                .client_secret
                .as_deref()
                .filter(|secret| !secret.is_empty())
                .map(str::to_string);
            let user_info = parsed.user_info.as_ref().map(|info| UserInfo {
                open_id: info.open_id.clone(),
                tenant_brand: info.tenant_brand.clone(),
            });
            if self.should_switch_to_lark(user_info.as_ref()) {
                if let Some(secret) = observed_secret {
                    self.remember_secret(&secret);
                }
                self.poll_domain = self.lark_domain.clone();
                self.switched_to_lark = true;
                wait_before_poll = Duration::ZERO;
                continue;
            }
            let client_id = parsed.client_id.as_deref().unwrap_or("");
            let client_secret = parsed.client_secret.as_deref().unwrap_or("");
            if !client_id.is_empty() && !client_secret.is_empty() {
                return Ok(AppCredentials {
                    client_id: client_id.to_string(),
                    client_secret: client_secret.to_string(),
                    user_info,
                });
            }
            if let Some(secret) = observed_secret {
                self.remember_secret(&secret);
            }
            wait_before_poll = self.next_wait(&parsed)?;
        }
    }

    fn should_switch_to_lark(&self, user_info: Option<&UserInfo>) -> bool {
        !self.switched_to_lark && user_info.and_then(|info| info.tenant_brand.as_deref()) == Some("lark")
    }

    fn remember_secret(&mut self, secret: &str) {
        if !secret.is_empty() && !self.redacted_secrets.iter().any(|known| known == secret) {
            self.redacted_secrets.push(secret.to_string());
        }
    }

    fn redaction_values(&self) -> Vec<String> {
        self.redacted_secrets.clone()
    }

    fn next_wait(&mut self, parsed: &PollResponseJson) -> Result<Duration, DeviceFlowError> {
        let code = parsed.error.as_deref().unwrap_or("");
        match code {
            "authorization_pending" | "" => Ok(self.interval),
            "slow_down" => {
                self.interval += SLOW_DOWN_STEP;
                Ok(self.interval)
            }
            _ => {
                let secrets = self.redaction_values();
                Err(classify_error(
                    code,
                    parsed.error_description.as_deref().unwrap_or(""),
                    &secrets,
                ))
            }
        }
    }
}

pub(crate) fn encode_addons(addons: &Value) -> Result<String, DeviceFlowError> {
    let compact = serde_json::to_vec(addons)
        .map_err(|error| DeviceFlowError::InvalidRequest(format!("addons encoding failed: {error}")))?;
    let compressed = gzip_bytes(&compact)?;
    Ok(URL_SAFE_NO_PAD.encode(compressed))
}

fn gzip_bytes(input: &[u8]) -> Result<Vec<u8>, DeviceFlowError> {
    if go_stores_incompressible(input) {
        return Ok(gzip_stored(input));
    }
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder
        .write_all(input)
        .map_err(|error| DeviceFlowError::InvalidRequest(format!("addons gzip failed: {error}")))?;
    encoder
        .finish()
        .map_err(|error| DeviceFlowError::InvalidRequest(format!("addons gzip failed: {error}")))
}

/// The Go SDK stores an incompressible payload as a raw DEFLATE block; mirror
/// its check so the recorded Go SDK fixture encodes byte-for-byte.
fn go_stores_incompressible(input: &[u8]) -> bool {
    if input.len() <= 1024 {
        return false;
    }
    let mut frequencies = [0usize; 256];
    for byte in input {
        frequencies[*byte as usize] += 1;
    }
    let average = input.len() as f64 / 256.0;
    let limit = input.len() as f64 * 2.0;
    let mut deviation = 0.0;
    for frequency in frequencies {
        let difference = frequency as f64 - average;
        deviation += difference * difference;
        if deviation >= limit {
            return false;
        }
    }
    true
}

fn gzip_stored(input: &[u8]) -> Vec<u8> {
    const HEADER: [u8; 10] = [0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0xff];
    let mut output = Vec::with_capacity(input.len() + 23);
    output.extend_from_slice(&HEADER);
    for chunk in input.chunks(65_535) {
        let length = chunk.len() as u16;
        output.push(0x00);
        output.extend_from_slice(&length.to_le_bytes());
        output.extend_from_slice(&(!length).to_le_bytes());
        output.extend_from_slice(chunk);
    }
    output.extend_from_slice(&[0x03, 0x00]);
    let mut crc = flate2::Crc::new();
    crc.update(input);
    output.extend_from_slice(&crc.sum().to_le_bytes());
    output.extend_from_slice(&(input.len() as u32).to_le_bytes());
    output
}

fn validate_options(options: &DeviceFlowOptions) -> Result<(), DeviceFlowError> {
    if options.source.trim().is_empty() {
        return Err(DeviceFlowError::InvalidRequest(
            "source must not be empty".to_string(),
        ));
    }
    if options.accounts_domain.trim().is_empty() || options.lark_accounts_domain.trim().is_empty() {
        return Err(DeviceFlowError::InvalidRequest(
            "accounts domain must not be empty".to_string(),
        ));
    }
    if let DeviceFlowMode::Update { app_id } = &options.mode
        && app_id.trim().is_empty()
    {
        return Err(DeviceFlowError::InvalidRequest(
            "app_id must not be empty".to_string(),
        ));
    }
    Ok(())
}

fn build_verification_url(raw: &str, options: &DeviceFlowOptions) -> Result<String, DeviceFlowError> {
    let mut url = Url::parse(raw).map_err(|error| {
        DeviceFlowError::InvalidResponse(format!("invalid verification_uri_complete: {error}"))
    })?;
    let existing: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| !MANAGED_QUERY_KEYS.contains(&key.as_ref()))
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.set_query(None);
    {
        let mut query = url.query_pairs_mut();
        for (key, value) in existing {
            query.append_pair(&key, &value);
        }
        query
            .append_pair("from", "sdk")
            .append_pair("tp", "sdk")
            .append_pair("source", &options.source);
        if let Some(name) = options.app_name.as_deref()
            && !name.is_empty()
        {
            query.append_pair("name", name);
        }
        if let Some(addons) = options.addons.as_ref() {
            let encoded = encode_addons(addons)?;
            query.append_pair("addons", &encoded);
        }
        match &options.mode {
            DeviceFlowMode::Create => {
                query.append_pair("createOnly", "true");
            }
            DeviceFlowMode::Update { app_id } => {
                query.append_pair("clientID", app_id);
            }
            DeviceFlowMode::Choose => {}
        }
    }
    Ok(url.into())
}

fn endpoint_url(domain: &str) -> String {
    format!("{}{REGISTRATION_PATH}", domain.trim_end_matches('/'))
}

fn parse_json<T: DeserializeOwned>(reply: &FormReply, what: &str) -> Result<T, DeviceFlowError> {
    serde_json::from_str(&reply.body).map_err(|_| {
        DeviceFlowError::InvalidResponse(format!("{what} response is not JSON (HTTP {})", reply.status))
    })
}

fn classify_error(code: &str, description: &str, secrets: &[String]) -> DeviceFlowError {
    let code = redact_secrets(code, secrets);
    let description = redact_secrets(description, secrets);
    match code.as_str() {
        "access_denied" => DeviceFlowError::AccessDenied { description },
        "expired_token" => DeviceFlowError::ExpiredToken { description },
        _ => DeviceFlowError::Unknown { code, description },
    }
}

fn redact_secrets(text: &str, secrets: &[String]) -> String {
    let mut redacted = text.to_string();
    let mut ordered: Vec<&str> = secrets
        .iter()
        .map(String::as_str)
        .filter(|secret| !secret.is_empty())
        .collect();
    ordered.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    for secret in ordered {
        redacted = redacted.replace(secret, REDACTED);
    }
    redacted
}

fn sanitize_error(error: DeviceFlowError, secrets: &[String]) -> DeviceFlowError {
    match error {
        DeviceFlowError::InvalidRequest(detail) => {
            DeviceFlowError::InvalidRequest(redact_secrets(&detail, secrets))
        }
        DeviceFlowError::InvalidResponse(detail) => {
            DeviceFlowError::InvalidResponse(redact_secrets(&detail, secrets))
        }
        DeviceFlowError::Transport(detail) => DeviceFlowError::Transport(redact_secrets(&detail, secrets)),
        DeviceFlowError::AccessDenied { description } => DeviceFlowError::AccessDenied {
            description: redact_secrets(&description, secrets),
        },
        DeviceFlowError::ExpiredToken { description } => DeviceFlowError::ExpiredToken {
            description: redact_secrets(&description, secrets),
        },
        DeviceFlowError::Unknown { code, description } => DeviceFlowError::Unknown {
            code: redact_secrets(&code, secrets),
            description: redact_secrets(&description, secrets),
        },
    }
}

fn timing_secs(seconds: i64, field: &str) -> Result<Duration, DeviceFlowError> {
    if seconds < 0 {
        return Err(DeviceFlowError::InvalidResponse(format!(
            "{field} must not be negative"
        )));
    }
    Ok(Duration::from_secs(seconds as u64))
}
