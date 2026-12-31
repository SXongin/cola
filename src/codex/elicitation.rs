//! The privileged MCP elicitation shapes (ticket #1094).
//!
//! Codex delivers a privileged approval as a standard `form` elicitation whose
//! `requestedSchema` is empty by contract; the decision lives in `_meta`
//! (`codex_approval_kind`, `tool_name`, `persist`, `origin`, …). This module
//! reads that discriminator and projects the request onto the neutral surface
//! cola can actually answer:
//!
//! - `mcp_tool_call` -> a Permission ask (once / always when offered / reject),
//!   with the session scope taken from this request's `_meta.persist`;
//! - `browser_auth` -> a Permission ask (approving starts the host's browser
//!   flow; the credential never reaches cola);
//! - `openai/userVerification` and an unknown privileged kind -> an
//!   action-required card (the host owns the proof);
//! - an empty or absent schema -> an action-required card, never a zero-field
//!   form and never a silent decline.
//!
//! Absent or changed `_meta` keys degrade to the ordinary form projection: the
//! discriminator is a newer contract than the pinned shape, so it is read
//! leniently and never allowed to fail the request.

use serde::Deserialize;
use serde_json::{Value, json};

use crate::backend::types::{
    FormFieldKind, PermissionDecision, PermissionRequest, QuestionInfo, QuestionOption, QuestionRequest,
    UncollectableReason,
};
use crate::error::{BridgeError, Result};
use crate::feishu::card::budget::SurfaceBudget;
use crate::feishu::card::clip;

use super::approvals::{Decode, metadata, permission};

/// One decoded `mcpServer/elicitation/request`: its thread plus the neutral
/// surface it projects onto (exactly one of the two).
pub(super) struct DecodedElicitation {
    pub(super) thread_id: String,
    pub(super) permission: Option<PermissionRequest>,
    pub(super) question: Option<QuestionRequest>,
}

pub(super) fn decode(params: &Value) -> std::result::Result<DecodedElicitation, Decode> {
    let elicitation: Elicitation = serde_json::from_value(params.clone())
        .map_err(|error| Decode::Malformed(format!("mcpServer/elicitation/request: {error}")))?;
    let meta = ElicitationMeta::parse(elicitation.meta.as_ref());
    let (permission, question) = match permission_from_elicitation(&elicitation, &meta) {
        Some(permission) => (Some(permission), None),
        None => (
            None,
            Some(
                question_from_elicitation(&elicitation, &meta)
                    .ok_or(Decode::CannotExpress("only form-mode elicitations have a card"))?,
            ),
        ),
    };
    Ok(DecodedElicitation {
        thread_id: elicitation.thread_id.clone(),
        permission,
        question,
    })
}

/// Answer a permission ask that was projected from an elicitation. `None` when
/// the action is not one of the privileged kinds (the caller reports the unknown
/// method).
pub(super) fn permission_result(
    action: Option<&str>,
    reply: &str,
    always_offered: bool,
    params: &Value,
) -> Option<Result<Value>> {
    match action? {
        "mcp_tool_call" => Some(match reply {
            "once" => Ok(json!({ "action": "accept" })),
            // The session scope is echoed only when this request offered it.
            "always" if always_offered => {
                let persist = ElicitationMeta::parse(params.get("_meta"))
                    .offered_persist()
                    .unwrap_or("session");
                Ok(json!({
                    "action": "accept",
                    "_meta": { "persist": persist },
                }))
            }
            "always" => {
                tracing::warn!(
                    "codex mcp_tool_call did not offer a session decision; declining instead of approximating"
                );
                Ok(decline(params))
            }
            "reject" => Ok(decline(params)),
            other => Err(unknown_reply(other)),
        }),
        // A browser sign-in: accepting lets the host's browser broker start the
        // flow; the credential stays on the host, so there is no `content`.
        "browser_auth" => Some(match reply {
            "once" => Ok(accept(params, None)),
            "always" if always_offered => Ok(accept(
                params,
                ElicitationMeta::parse(params.get("_meta")).offered_persist(),
            )),
            "always" => {
                tracing::warn!(
                    "codex browser_auth did not offer a session decision; declining instead of approximating"
                );
                Ok(decline(params))
            }
            "reject" => Ok(decline(params)),
            other => Err(unknown_reply(other)),
        }),
        _ => None,
    }
}

fn unknown_reply(reply: &str) -> BridgeError {
    BridgeError::Client {
        client: "codex",
        detail: format!("unknown permission reply `{reply}`"),
    }
}

/// The protocol's refusal for an elicitation, carrying the browser challenge
/// id when the request named one (the host correlates the declined challenge
/// by it). No other `_meta` is echoed.
pub(super) fn decline(params: &Value) -> Value {
    let mut result = json!({ "action": "decline" });
    if let Some(challenge) = browser_auth_challenge(params) {
        result["_meta"] = json!({ "browser_auth_challenge_id": challenge });
    }
    result
}

/// The accept frame for a browser authorization: the challenge correlation
/// and, when the request offered one, the session persist echo.
fn accept(params: &Value, persist: Option<&str>) -> Value {
    let mut meta = serde_json::Map::new();
    if let Some(challenge) = browser_auth_challenge(params) {
        meta.insert("browser_auth_challenge_id".into(), json!(challenge));
    }
    if let Some(persist) = persist {
        meta.insert("persist".into(), json!(persist));
    }
    if meta.is_empty() {
        json!({ "action": "accept" })
    } else {
        json!({ "action": "accept", "_meta": meta })
    }
}

fn browser_auth_challenge(params: &Value) -> Option<&str> {
    params
        .get("_meta")
        .and_then(|meta| meta.get("browser_auth_challenge_id"))
        .and_then(Value::as_str)
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Elicitation {
    server_name: String,
    thread_id: String,
    #[serde(default)]
    turn_id: Option<String>,
    /// A `form`/`openai/form` explanation. A `openai/userVerification` carries
    /// `title`/`description` instead, so this field is optional rather than a
    /// decode failure for that mode.
    #[serde(default)]
    message: String,
    mode: String,
    #[serde(default)]
    requested_schema: Option<Value>,
    /// The browser handoff a `url`-mode elicitation would open. cola declines
    /// the mode outright (a browser interaction it cannot deliver), so the
    /// field is decoded for the wire shape and read by no one; the mode check
    /// is what declines. A future projector is its only reader.
    #[serde(default)]
    url: Option<String>,
    /// The server's id for that handoff, captured beside `url` for the same
    /// wire-shape reason. Unread until a mode can submit it.
    #[serde(default)]
    elicitation_id: Option<String>,
    /// `openai/userVerification`'s headline and explanation.
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: String,
    /// `openai/userVerification`'s device proof. cola never produces one; the
    /// field is captured so the shape decodes and the card can name it.
    #[serde(default)]
    challenge: Option<String>,
    /// The privileged-approval discriminator (`codex_approval_kind`, and the
    /// facts beside it). Read by [`ElicitationMeta`] (ticket #1094).
    #[serde(default, rename = "_meta")]
    pub(super) meta: Option<Value>,
}

/// The privileged-approval facts an elicitation's `_meta` carries (the
/// `codex_*` protocol keys, pinned in `protocol/src/mcp_approval_meta.rs`).
///
/// Every fact is optional and every lookup is lenient: `_meta` is a newer
/// contract than the pinned `form` shape, so an absent, renamed or changed key
/// must degrade to the ordinary form projection — never fail the request
/// (ticket #1094's last acceptance criterion).
#[derive(Default)]
struct ElicitationMeta<'a> {
    approval_kind: Option<&'a str>,
    request_type: Option<&'a str>,
    tool_name: Option<&'a str>,
    tool_params: Option<&'a Value>,
    tool_params_display: Option<&'a Value>,
    connector_id: Option<&'a str>,
    connector_name: Option<&'a str>,
    requires_user_input: bool,
    /// A string or an array of offered modes (`session`, `always`).
    persist: Option<&'a Value>,
    origin: Option<&'a str>,
    reason: Option<&'a str>,
}

impl<'a> ElicitationMeta<'a> {
    fn parse(meta: Option<&'a Value>) -> Self {
        let object = meta.and_then(Value::as_object);
        let text = |key: &str| object.and_then(|meta| meta.get(key)).and_then(Value::as_str);
        let value = |key: &str| object.and_then(|meta| meta.get(key));
        Self {
            approval_kind: text("codex_approval_kind"),
            request_type: text("codex_request_type"),
            tool_name: text("tool_name"),
            tool_params: value("tool_params"),
            tool_params_display: value("tool_params_display"),
            connector_id: text("connector_id"),
            connector_name: text("connector_name"),
            requires_user_input: object
                .and_then(|meta| meta.get("codex_requires_user_input"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            persist: value("persist"),
            origin: text("origin"),
            reason: text("reason"),
        }
    }

    /// Whether the request is a privileged approval (`mcp_tool_call`,
    /// `browser_auth`, or an approval-typed request cola does not know). Such a
    /// request is never silently declined: a shape cola cannot express gets an
    /// action-required card and stays pending for a peer/host.
    fn privileged(&self) -> bool {
        self.approval_kind.is_some() || self.request_type == Some("approval_request")
    }

    /// The persistent mode this request offers, if any. `session` wins when
    /// both are offered, so the card's one 「始终允许」 control grants the
    /// narrower scope.
    fn offered_persist(&self) -> Option<&'static str> {
        let offers = |mode: &str| match self.persist {
            Some(Value::String(value)) => value == mode,
            Some(Value::Array(values)) => values.iter().any(|value| value.as_str() == Some(mode)),
            _ => false,
        };
        if offers("session") {
            Some("session")
        } else if offers("always") {
            Some("always")
        } else {
            None
        }
    }
}

/// The bound on a `tool_params` summary projected onto a permission target.
/// The card exists to identify the call, not to echo an argument payload — a
/// `tool_params` can carry a path, a URL or a credential-adjacent value.
pub(super) const TOOL_PARAMS_SUMMARY_MAX: usize = 700;

fn permission_from_elicitation(
    elicitation: &Elicitation,
    meta: &ElicitationMeta<'_>,
) -> Option<PermissionRequest> {
    match meta.approval_kind {
        Some("mcp_tool_call") => Some(permission_from_mcp_tool_call(elicitation, meta)),
        // Browser sign-in belongs to the host's browser broker: the credential
        // form is never collected on a shared card. Approving lets the host
        // start the flow; the decision is still the user's, never the flag's.
        Some("browser_auth") => Some(permission_from_browser_auth(elicitation, meta)),
        // Device verification and an unknown approval kind fall through to
        // the action-required card below: the host owns the proof.
        _ => None,
    }
}

fn permission_from_mcp_tool_call(elicitation: &Elicitation, meta: &ElicitationMeta<'_>) -> PermissionRequest {
    let server = elicitation.server_name.trim();
    let actor = meta
        .connector_name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(server);
    let mut patterns = Vec::new();
    match meta.tool_name.filter(|tool| !tool.trim().is_empty()) {
        Some(tool) => patterns.push(format!("{actor} · {tool}")),
        None => patterns.push(actor.to_string()),
    }
    if let Some(params) = tool_params_summary(meta) {
        patterns.push(params);
    }
    patterns.retain(|pattern| !pattern.trim().is_empty());
    let reason = (!elicitation.message.trim().is_empty()).then(|| elicitation.message.clone());
    let mut request = permission(
        "",
        &elicitation.thread_id,
        "mcp_tool_call",
        patterns,
        metadata(&[("reason", reason)]),
        // The session scope is this request's offer, not the method's
        // advertised variant (the decode step leaves elicitations alone).
        meta.offered_persist().is_some(),
    );
    // The operator's decision (2026-11-30, #1094): `/autoaccept` covers MCP
    // tool calls like any other permission. A browser-origin grant is the
    // exception (#1054): it is consent for a site, never implicitly accepted.
    request.decision = if is_browser_origin_grant(meta) {
        PermissionDecision::Explicit
    } else {
        PermissionDecision::Ordinary
    };
    request
}

/// Whether an `mcp_tool_call` is a Browser site-access consent. The host
/// raises it as `access_browser_origin` from the `browser-use` connector;
/// matching either the tool name or the connector plus an origin keeps the
/// consent explicit even if the other key is renamed.
fn is_browser_origin_grant(meta: &ElicitationMeta<'_>) -> bool {
    meta.tool_name == Some("access_browser_origin")
        || (meta.connector_id == Some("browser-use") && meta.origin.is_some())
}

fn permission_from_browser_auth(elicitation: &Elicitation, meta: &ElicitationMeta<'_>) -> PermissionRequest {
    let patterns = meta
        .origin
        .filter(|origin| !origin.trim().is_empty())
        .map(|origin| vec![origin.to_string()])
        .unwrap_or_default();
    let reason = meta
        .reason
        .filter(|reason| !reason.trim().is_empty())
        .map(str::to_string)
        .or_else(|| (!elicitation.message.trim().is_empty()).then(|| elicitation.message.clone()));
    let mut request = permission(
        "",
        &elicitation.thread_id,
        "browser_auth",
        patterns,
        metadata(&[("reason", reason)]),
        // A browser authorization may itself offer a session scope; the card
        // and the answer follow this request's `_meta.persist`.
        meta.offered_persist().is_some(),
    );
    // Approving here only lets the host's browser broker start the sign-in;
    // the credential/flow itself stays on the host. The decision is still the
    // user's, so `/autoaccept` does not answer a browser authorization.
    request.decision = PermissionDecision::Explicit;
    request
}

/// Parameter names whose values must never reach the shared card. The check is
/// a case-insensitive substring match so a vendor's `db_password` or
/// `refreshToken` is covered too.
const SECRET_PARAM_MARKERS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "apikey",
    "authorization",
    "cookie",
    "credential",
    "privatekey",
    "clientsecret",
];

fn is_secret_param(name: &str) -> bool {
    // Normalise separators so `api-key`, `api_key` and `apiKey` are one key.
    let name: String = name
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    SECRET_PARAM_MARKERS.iter().any(|marker| name.contains(marker))
}

/// A recursive redaction of a `tool_params` tree. A value under a secret-like
/// key becomes `"[redacted]"`; everything else is kept for the bounded summary.
fn redact_tool_params(value: &Value) -> Value {
    match value {
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(key, value)| {
                    let value = if is_secret_param(key) {
                        Value::String("[redacted]".into())
                    } else {
                        redact_tool_params(value)
                    };
                    (key.clone(), value)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(redact_tool_params).collect()),
        other => other.clone(),
    }
}

/// A display value as it reaches the card: a JSON-encoded string is parsed and
/// recursively redacted; plain text is left as-is.
fn redact_display_value(value: &Value) -> String {
    match value {
        Value::String(text) => match serde_json::from_str::<Value>(text) {
            Ok(parsed) => redact_tool_params(&parsed).to_string(),
            Err(_) => text.clone(),
        },
        other => redact_tool_params(other).to_string(),
    }
}

/// A bounded, one-line summary of a tool call's arguments. The rendered
/// display params are preferred (they are already the wire's human shape);
/// the raw JSON is the fallback. **Secret-like values are redacted** before
/// either shape reaches the shared card (issue #1094's review): a tool argument
/// is not a credential surface.
fn tool_params_summary(meta: &ElicitationMeta<'_>) -> Option<String> {
    if let Some(entries) = meta.tool_params_display.and_then(Value::as_array) {
        let lines: Vec<String> = entries
            .iter()
            .filter_map(|entry| {
                let name = entry.get("name").and_then(Value::as_str)?;
                let label = entry
                    .get("display_name")
                    .or_else(|| entry.get("displayName"))
                    .and_then(Value::as_str)
                    .unwrap_or(name);
                if is_secret_param(name) || is_secret_param(label) {
                    return Some(format!("{label}: [redacted]"));
                }
                let value = entry.get("value")?;
                let value = redact_display_value(value);
                Some(format!("{label}: {value}"))
            })
            .collect();
        if !lines.is_empty() {
            return Some(clip::clip(&lines.join(", ")).cut(SurfaceBudget::chars(TOOL_PARAMS_SUMMARY_MAX)));
        }
    }
    let params = meta.tool_params.filter(|params| !params.is_null())?;
    Some(
        clip::clip(&redact_tool_params(params).to_string())
            .cut(SurfaceBudget::chars(TOOL_PARAMS_SUMMARY_MAX)),
    )
}

/// The card for a privileged request whose shape cola cannot express: visible
/// and explainable, and **never** resolved on another client's behalf. The
/// request stays pending until the user declines it or the host answers it.
fn action_required_question(elicitation: &Elicitation) -> QuestionRequest {
    let title = [&elicitation.message, &elicitation.title, &elicitation.description]
        .into_iter()
        .find(|text| !text.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| elicitation.server_name.clone());
    QuestionRequest {
        id: String::new(),
        session_id: elicitation.thread_id.clone(),
        title,
        questions: Vec::new(),
        uncollectable: Some(UncollectableReason::ActionRequired),
        scope: crate::backend::types::RequestScope::Session,
        server: None,
        message: None,
        url: None,
        supports_cancel: false,
    }
}

/// A form-mode elicitation projected onto the neutral typed form. `None` when
/// the mode is `url` (a browser interaction cola cannot deliver) or a plain
/// form field's schema cannot be expressed (a nested object): the caller
/// declines rather than inventing a control. An OpenAI form and an otherwise
/// empty schema become an action-required card instead (ticket #1094).
fn question_from_elicitation(
    elicitation: &Elicitation,
    meta: &ElicitationMeta<'_>,
) -> Option<QuestionRequest> {
    // An approval cola does not know how to project is still shown, never
    // declined behind a peer client's back. This check precedes `url` on
    // purpose: a privileged request must not be auto-declined just because its
    // shape is the (otherwise unsupported) browser-handoff mode.
    if meta.privileged() {
        return Some(action_required_question(elicitation));
    }
    if elicitation.mode == "url" {
        return None;
    }
    // Device verification is host-only whatever schema it carries: never a
    // form cola could submit, even if a future wire adds fields.
    if elicitation.mode == "openai/userVerification" {
        return Some(action_required_question(elicitation));
    }
    let openai_form = matches!(elicitation.mode.as_str(), "openai/form" | "openaiForm");
    let Some(schema) = elicitation.requested_schema.as_ref() else {
        return Some(action_required_question(elicitation));
    };
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return Some(action_required_question(elicitation));
    };
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();

    let mut questions = Vec::with_capacity(properties.len());
    for (name, field) in properties {
        let Some(question) = elicitation_field(name, field, required.iter().any(|key| *key == name)) else {
            return (openai_form || meta.requires_user_input).then(|| action_required_question(elicitation));
        };
        questions.push(question);
    }
    // A zero-field form has no submit control at all (a card with only
    // reject); render an action-required card instead, never a zero-field ask.
    if questions.is_empty() {
        return Some(action_required_question(elicitation));
    }
    // A secret-format field is uncollectable whichever owner the form has: the
    // card is a shared surface either way (ADR-0103's 2026-11-09 update), and
    // the renderer refuses `secret` fields independently.
    let uncollectable = questions
        .iter()
        .any(|question| question.secret)
        .then_some(UncollectableReason::SecretInput);
    Some(QuestionRequest {
        id: String::new(),
        session_id: elicitation.thread_id.clone(),
        // The elicitation's message is its human explanation; with sparse
        // field schemas it is the only text that says what is being asked.
        // The server name is the fallback when the message is empty.
        title: if elicitation.message.trim().is_empty() {
            elicitation.server_name.clone()
        } else {
            elicitation.message.clone()
        },
        questions,
        uncollectable,
        // Codex elicitations are thread-backed: they keep the session path.
        scope: crate::backend::types::RequestScope::Session,
        server: None,
        message: None,
        url: None,
        supports_cancel: false,
    })
}

fn elicitation_field(name: &str, field: &Value, required: bool) -> Option<QuestionInfo> {
    let kind_name = field.get("type").and_then(Value::as_str)?;
    let description = field
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let title = field.get("title").and_then(Value::as_str).unwrap_or(name);
    let (kind, options, custom) = match kind_name {
        "boolean" => (FormFieldKind::Boolean, Vec::new(), false),
        "number" => (FormFieldKind::Number, Vec::new(), false),
        "integer" => (FormFieldKind::Integer, Vec::new(), false),
        "string" => {
            let options = enum_options(field);
            let custom = options.is_empty();
            (FormFieldKind::String, options, custom)
        }
        "array" => {
            let items = field.get("items")?;
            let options = enum_options(items);
            if options.is_empty() {
                return None;
            }
            (FormFieldKind::Multiselect, options, false)
        }
        _ => return None,
    };
    let question = if field.get("description").is_some() {
        description.to_string()
    } else {
        title.to_string()
    };
    // The MCP schema has no `password` format today; the guard covers the
    // shape the protocol permits, matching the V2 decoder (`password`, and
    // defensively `secret`) and the renderer's own refusal.
    let secret = field
        .get("format")
        .and_then(Value::as_str)
        .is_some_and(|format| matches!(format, "password" | "secret"));
    Some(QuestionInfo {
        key: name.to_string(),
        question,
        header: title.to_string(),
        kind,
        options,
        custom: Some(custom),
        required,
        min_length: None,
        allow_empty_required: false,
        url: None,
        default_value: None,
        accept_blank_submit: false,
        secret,
        masked: false,
    })
}

fn enum_options(field: &Value) -> Vec<QuestionOption> {
    if let Some(values) = field.get("enum").and_then(Value::as_array) {
        return values
            .iter()
            .filter_map(Value::as_str)
            .map(|value| QuestionOption {
                value: value.to_string(),
                label: value.to_string(),
                description: String::new(),
            })
            .collect();
    }
    field
        .get("oneOf")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|option| {
            let value = option.get("const").and_then(Value::as_str)?;
            Some(QuestionOption {
                value: value.to_string(),
                label: option
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or(value)
                    .to_string(),
                description: String::new(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn elicitation(mode: &str, message: &str) -> Elicitation {
        Elicitation {
            server_name: "srv".into(),
            thread_id: "thread".into(),
            turn_id: None,
            message: message.into(),
            mode: mode.into(),
            requested_schema: None,
            url: None,
            elicitation_id: None,
            title: String::new(),
            description: String::new(),
            challenge: None,
            meta: None,
        }
    }

    fn meta(value: &Value) -> ElicitationMeta<'_> {
        ElicitationMeta::parse(Some(value))
    }

    #[test]
    fn meta_persist_accepts_string_array_and_other() {
        let value = json!({ "persist": "session" });
        assert!(meta(&value).offered_persist().is_some());
        let value = json!({ "persist": ["always", "session"] });
        assert!(meta(&value).offered_persist().is_some());
        let value = json!({ "persist": ["always"] });
        assert_eq!(meta(&value).offered_persist(), Some("always"));
        let value = json!({ "persist": "always" });
        assert_eq!(meta(&value).offered_persist(), Some("always"));
        let value = json!({ "persist": 42 });
        assert!(meta(&value).offered_persist().is_none());
    }

    #[test]
    fn meta_privileged_from_kind_or_request_type() {
        assert!(meta(&json!({ "codex_approval_kind": "mcp_tool_call" })).privileged());
        assert!(meta(&json!({ "codex_request_type": "approval_request" })).privileged());
        assert!(!meta(&json!({ "unrelated": true })).privileged());
        assert!(!meta(&json!("not-an-object")).privileged());
        assert!(!meta(&json!({ "codex_approval_kind": 7 })).privileged());
    }

    #[test]
    fn mcp_tool_call_uses_display_params_and_redacts_secrets() {
        let e = elicitation("form", "Allow the call?");
        let value = json!({
            "tool_name": "write_record",
            "connector_name": "connector",
            "persist": "session",
            "tool_params_display": [
                { "name": "value", "display_name": "Value", "value": "42" },
                { "name": "password", "value": "secret-value" }
            ]
        });
        let request = permission_from_mcp_tool_call(&e, &meta(&value));
        assert_eq!(request.permission.as_deref(), Some("mcp_tool_call"));
        assert!(request.always_supported());
        assert_eq!(request.decision, PermissionDecision::Ordinary);
        let summary = request.patterns.join(" ");
        assert!(summary.contains("connector · write_record"), "{summary}");
        assert!(summary.contains("Value: 42"), "{summary}");
        assert!(summary.contains("password: [redacted]"), "{summary}");
        assert!(!summary.contains("secret-value"), "{summary}");
    }

    #[test]
    fn display_param_values_are_redacted_recursively() {
        let e = elicitation("form", "");
        let value = json!({
            "tool_params_display": [
                {
                    "name": "payload",
                    "value": { "password": "secret-value", "keep": "visible" }
                }
            ]
        });
        let request = permission_from_mcp_tool_call(&e, &meta(&value));
        let summary = request.patterns.join(" ");
        assert!(summary.contains("payload"), "{summary}");
        assert!(summary.contains("visible"), "{summary}");
        assert!(!summary.contains("secret-value"), "{summary}");
        assert!(summary.contains("[redacted]"), "{summary}");
    }

    #[test]
    fn display_param_json_strings_are_redacted() {
        let e = elicitation("form", "");
        let value = json!({
            "tool_params_display": [
                {
                    "name": "payload",
                    "value": "{\"password\":\"secret-value\",\"keep\":\"visible\"}"
                }
            ]
        });
        let request = permission_from_mcp_tool_call(&e, &meta(&value));
        let summary = request.patterns.join(" ");
        assert!(summary.contains("visible"), "{summary}");
        assert!(!summary.contains("secret-value"), "{summary}");
        assert!(summary.contains("[redacted]"), "{summary}");
    }

    #[test]
    fn raw_tool_params_redact_secret_keys_recursively() {
        let e = elicitation("form", "");
        let value = json!({
            "tool_params": {
                "ok": "visible",
                "password": "secret-value",
                "nested": { "refreshToken": "token-value", "keep": "kept" }
            }
        });
        let request = permission_from_mcp_tool_call(&e, &meta(&value));
        let summary = request.patterns.join(" ");
        assert!(summary.contains("visible"), "{summary}");
        assert!(summary.contains("kept"), "{summary}");
        assert!(!summary.contains("secret-value"), "{summary}");
        assert!(!summary.contains("token-value"), "{summary}");
    }

    #[test]
    fn browser_auth_falls_back_to_the_message_and_empty_origin() {
        let e = elicitation("form", "Sign in to continue.");
        let request = permission_from_browser_auth(&e, &meta(&json!({})));
        assert_eq!(request.permission.as_deref(), Some("browser_auth"));
        assert_eq!(request.decision, PermissionDecision::Explicit);
        assert!(request.patterns.is_empty());
        assert_eq!(
            request
                .metadata
                .as_ref()
                .and_then(|m| m.get("reason"))
                .and_then(Value::as_str),
            Some("Sign in to continue.")
        );
    }

    #[test]
    fn action_required_question_falls_back_to_the_server_name() {
        let e = elicitation("form", "");
        let request = action_required_question(&e);
        assert_eq!(request.title, "srv");
        assert_eq!(request.uncollectable, Some(UncollectableReason::ActionRequired));
    }

    #[test]
    fn url_mode_has_no_card() {
        let mut e = elicitation("url", "Open this");
        e.url = Some("https://example.test/consent".into());
        assert!(question_from_elicitation(&e, &meta(&json!({}))).is_none());
    }

    #[test]
    fn missing_or_malformed_schema_is_action_required() {
        let e = elicitation("form", "Continue?");
        assert_eq!(
            question_from_elicitation(&e, &meta(&json!({})))
                .unwrap()
                .uncollectable,
            Some(UncollectableReason::ActionRequired)
        );
        let mut e = elicitation("form", "Continue?");
        e.requested_schema = Some(json!({ "properties": [] }));
        assert_eq!(
            question_from_elicitation(&e, &meta(&json!({})))
                .unwrap()
                .uncollectable,
            Some(UncollectableReason::ActionRequired)
        );
        let e = elicitation("openai/form", "Continue?");
        assert_eq!(
            question_from_elicitation(&e, &meta(&json!({})))
                .unwrap()
                .uncollectable,
            Some(UncollectableReason::ActionRequired)
        );
    }

    #[test]
    fn field_kinds_are_projected() {
        let mut e = elicitation("form", "Fill");
        e.requested_schema = Some(json!({
            "type": "object",
            "properties": {
                "flag": { "type": "boolean" },
                "count": { "type": "number" },
                "whole": { "type": "integer" },
                "choice": { "type": "string", "enum": ["a", "b"] },
                "many": { "type": "array", "items": { "type": "string", "enum": ["x"] } },
                "one": { "type": "string", "oneOf": [{ "const": "c", "title": "C" }] }
            }
        }));
        let request = question_from_elicitation(&e, &meta(&json!({}))).unwrap();
        assert_eq!(request.questions.len(), 6);
        assert_eq!(request.uncollectable, None);
        let kinds: Vec<FormFieldKind> = request.questions.iter().map(|q| q.kind).collect();
        assert!(kinds.contains(&FormFieldKind::Boolean));
        assert!(kinds.contains(&FormFieldKind::Number));
        assert!(kinds.contains(&FormFieldKind::Integer));
        assert!(kinds.contains(&FormFieldKind::Multiselect));
    }

    #[test]
    fn unexpressible_field_keeps_the_plain_form_decline() {
        let mut e = elicitation("form", "Fill");
        e.requested_schema = Some(json!({
            "type": "object",
            "properties": { "many": { "type": "array", "items": { "type": "string" } } }
        }));
        assert!(question_from_elicitation(&e, &meta(&json!({}))).is_none());
        e.mode = "openai/form".into();
        assert_eq!(
            question_from_elicitation(&e, &meta(&json!({})))
                .unwrap()
                .uncollectable,
            Some(UncollectableReason::ActionRequired)
        );
    }

    #[test]
    fn a_secret_field_makes_the_form_uncollectable() {
        let mut e = elicitation("form", "Fill");
        e.requested_schema = Some(json!({
            "type": "object",
            "properties": { "password": { "type": "string", "format": "password" } }
        }));
        let request = question_from_elicitation(&e, &meta(&json!({}))).unwrap();
        assert_eq!(request.uncollectable, Some(UncollectableReason::SecretInput));
    }

    #[test]
    fn permission_result_covers_every_kind_and_reply() {
        let mcp_params = json!({ "_meta": { "persist": "session" } });
        let browser_params = json!({
            "_meta": {
                "codex_approval_kind": "browser_auth",
                "browser_auth_challenge_id": "challenge-1",
                "persist": "session"
            }
        });
        let accept = json!({ "action": "accept" });
        let accept_session = json!({ "action": "accept", "_meta": { "persist": "session" } });
        let accept_challenge = json!({
            "action": "accept",
            "_meta": { "browser_auth_challenge_id": "challenge-1" }
        });
        let decline = json!({ "action": "decline" });
        let decline_challenge = json!({
            "action": "decline",
            "_meta": { "browser_auth_challenge_id": "challenge-1" }
        });
        assert_eq!(
            permission_result(Some("mcp_tool_call"), "once", true, &mcp_params)
                .unwrap()
                .unwrap(),
            accept
        );
        assert_eq!(
            permission_result(Some("mcp_tool_call"), "always", true, &mcp_params)
                .unwrap()
                .unwrap(),
            accept_session
        );
        assert_eq!(
            permission_result(Some("mcp_tool_call"), "always", false, &mcp_params)
                .unwrap()
                .unwrap(),
            decline
        );
        assert_eq!(
            permission_result(Some("mcp_tool_call"), "reject", true, &mcp_params)
                .unwrap()
                .unwrap(),
            decline
        );
        assert_eq!(
            permission_result(Some("browser_auth"), "once", false, &browser_params)
                .unwrap()
                .unwrap(),
            accept_challenge
        );
        assert_eq!(
            permission_result(Some("browser_auth"), "always", true, &browser_params)
                .unwrap()
                .unwrap(),
            json!({
                "action": "accept",
                "_meta": {
                    "persist": "session",
                    "browser_auth_challenge_id": "challenge-1"
                }
            })
        );
        assert_eq!(
            permission_result(Some("browser_auth"), "reject", false, &browser_params)
                .unwrap()
                .unwrap(),
            decline_challenge
        );
        assert!(permission_result(Some("user_verification"), "once", false, &mcp_params).is_none());
        assert!(permission_result(None, "once", false, &mcp_params).is_none());
        assert!(
            permission_result(Some("mcp_tool_call"), "other", true, &mcp_params)
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn a_persist_always_offer_is_echoed() {
        let params = json!({
            "_meta": { "codex_approval_kind": "mcp_tool_call", "persist": "always" }
        });
        assert_eq!(
            permission_result(Some("mcp_tool_call"), "always", true, &params)
                .unwrap()
                .unwrap(),
            json!({ "action": "accept", "_meta": { "persist": "always" } })
        );
        let both = json!({
            "_meta": {
                "codex_approval_kind": "mcp_tool_call",
                "persist": ["session", "always"]
            }
        });
        assert_eq!(
            permission_result(Some("mcp_tool_call"), "always", true, &both)
                .unwrap()
                .unwrap(),
            json!({ "action": "accept", "_meta": { "persist": "session" } })
        );
        let browser = json!({
            "_meta": {
                "codex_approval_kind": "browser_auth",
                "browser_auth_challenge_id": "challenge-1",
                "persist": "always"
            }
        });
        assert_eq!(
            permission_result(Some("browser_auth"), "always", true, &browser)
                .unwrap()
                .unwrap(),
            json!({
                "action": "accept",
                "_meta": {
                    "persist": "always",
                    "browser_auth_challenge_id": "challenge-1"
                }
            })
        );
    }

    #[test]
    fn hyphenated_secret_keys_are_redacted() {
        let e = elicitation("form", "");
        let value = json!({
            "tool_params": {
                "api-key": "sk-secret",
                "x-api-key": "sk-secret-2",
                "access-token": "token-secret",
                "private-key": "private-secret",
                "client-secret": "client-secret-value",
                "keep": "visible"
            }
        });
        let request = permission_from_mcp_tool_call(&e, &meta(&value));
        let summary = request.patterns.join(" ");
        assert!(summary.contains("visible"), "{summary}");
        for secret in [
            "sk-secret",
            "sk-secret-2",
            "token-secret",
            "private-secret",
            "client-secret-value",
        ] {
            assert!(!summary.contains(secret), "{secret} leaked: {summary}");
        }
        assert!(summary.contains("[redacted]"), "{summary}");
    }

    #[test]
    fn decode_reports_malformed_and_unexpressible() {
        assert!(matches!(decode(&json!({})), Err(Decode::Malformed(_))));
        let params = json!({
            "serverName": "srv",
            "threadId": "thread",
            "message": "Fill",
            "mode": "form",
            "requestedSchema": {
                "type": "object",
                "properties": { "many": { "type": "array", "items": { "type": "string" } } }
            }
        });
        assert!(matches!(decode(&params), Err(Decode::CannotExpress(_))));
    }
}
