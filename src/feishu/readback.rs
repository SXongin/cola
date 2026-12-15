//! Read-only parsing of Feishu's application self-readback APIs. Only `GET`
//! calls back these types: changing an app is never part of `cola doctor`.

use serde_json::Value;

/// Bound every read-only app-state GET so doctor and setup cannot hang on a
/// Feishu endpoint that accepts the connection but never completes.
pub(crate) const READBACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

pub(crate) const MISSING_SELF_MANAGE_CODE: i64 = 99991672;
pub(crate) const APP_UNAVAILABLE_CODE: i64 = 212100;

const APP_NOT_IN_TENANT_CODE: i64 = 210504;
const NO_SUCH_APP_CODE: i64 = 210506;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ApiReadError {
    MissingSelfManage { code: i64, message: String },
    AppUnavailable { code: i64, message: String },
    Api { code: i64, message: String },
    Http { status: u16, message: String },
    Parse(String),
    Timeout(String),
    Transport(String),
}

impl std::fmt::Display for ApiReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingSelfManage { code, message } => {
                write!(f, "缺少应用自检权限（code={code}）：{message}")
            }
            Self::AppUnavailable { code, message } => {
                write!(f, "应用未安装或当前租户不可见（code={code}）：{message}")
            }
            Self::Api { code, message } => write!(f, "飞书 API 错误（code={code}）：{message}"),
            Self::Http { status, message } => write!(f, "HTTP {status}：{message}"),
            Self::Parse(detail) => write!(f, "响应解析失败：{detail}"),
            Self::Timeout(detail) => write!(f, "请求超时：{detail}"),
            Self::Transport(detail) => write!(f, "网络错误：{detail}"),
        }
    }
}

pub(crate) fn parse_api_response(status: u16, body: &str, what: &str) -> Result<Value, ApiReadError> {
    let value: Value =
        serde_json::from_str(body).map_err(|error| ApiReadError::Parse(format!("{what}: {error}")))?;
    let code = value
        .get("code")
        .and_then(Value::as_i64)
        .ok_or_else(|| ApiReadError::Parse(format!("{what}: missing code")))?;
    if code == 0 {
        if (200..300).contains(&status) {
            return Ok(value);
        }
        return Err(ApiReadError::Http {
            status,
            message: format!("{what}: HTTP {status} with code 0"),
        });
    }
    let message = value
        .get("msg")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    Err(classify_api_error(code, message))
}

fn classify_api_error(code: i64, message: String) -> ApiReadError {
    match code {
        MISSING_SELF_MANAGE_CODE => ApiReadError::MissingSelfManage { code, message },
        APP_UNAVAILABLE_CODE | APP_NOT_IN_TENANT_CODE | NO_SUCH_APP_CODE => {
            ApiReadError::AppUnavailable { code, message }
        }
        _ => ApiReadError::Api { code, message },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AppInfo {
    pub online_version_id: Option<String>,
    pub unaudit_version_id: Option<String>,
    pub scopes: Vec<String>,
    pub callbacks: Vec<String>,
}

impl AppInfo {
    pub(crate) fn from_response(value: &Value) -> Result<Self, String> {
        let app = value
            .get("data")
            .and_then(|data| data.get("app"))
            .ok_or_else(|| "missing data.app".to_string())?;
        let callbacks = app
            .get("callback_info")
            .and_then(|info| info.get("subscribed_callbacks"))
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self {
            online_version_id: non_empty_string(app.get("online_version_id")),
            unaudit_version_id: non_empty_string(app.get("unaudit_version_id")),
            scopes: scope_names(app.get("scopes")),
            callbacks,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AppVersionInfo {
    pub status: i64,
    /// `ability.bot` is `{}` on a bot-capable version; absent or null is not.
    pub bot_capability: bool,
    pub events: Vec<String>,
}

impl AppVersionInfo {
    pub(crate) fn from_response(value: &Value) -> Result<Self, String> {
        let version = value
            .get("data")
            .and_then(|data| data.get("app_version"))
            .ok_or_else(|| "missing data.app_version".to_string())?;
        let status = version.get("status").and_then(Value::as_i64).unwrap_or(0);
        let bot_capability = version
            .get("ability")
            .and_then(|ability| ability.get("bot"))
            .is_some_and(|bot| !matches!(bot, Value::Null | Value::Bool(false)));
        let mut events: Vec<String> = version
            .get("events")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if let Some(infos) = version.get("event_infos").and_then(Value::as_array) {
            events.extend(
                infos
                    .iter()
                    .filter_map(|info| info.get("event_type").and_then(Value::as_str))
                    .map(str::to_string),
            );
        }
        events.sort();
        events.dedup();
        Ok(Self {
            status,
            bot_capability,
            events,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScopeGrant {
    pub scope_name: String,
    pub grant_status: i64,
}

impl ScopeGrant {
    pub(crate) fn list_from_response(value: &Value) -> Result<Vec<Self>, String> {
        let items = value
            .get("data")
            .and_then(|data| data.get("scopes"))
            .and_then(Value::as_array)
            .ok_or_else(|| "missing data.scopes".to_string())?;
        Ok(items
            .iter()
            .filter_map(|item| {
                let scope_name = item.get("scope_name").and_then(Value::as_str)?;
                Some(Self {
                    scope_name: scope_name.to_string(),
                    grant_status: item.get("grant_status").and_then(Value::as_i64).unwrap_or(0),
                })
            })
            .collect())
    }
}

fn non_empty_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn scope_names(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("scope").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}
