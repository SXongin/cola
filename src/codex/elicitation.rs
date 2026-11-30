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
//! - `openai/userVerification` -> a reject-only Permission ask (the host owns
//!   the device proof);
//! - an unknown privileged kind / an empty schema -> an action-required card,
//!   never a zero-field form and never a silent decline.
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
            "always" if always_offered => Ok(json!({
                "action": "accept",
                "_meta": { "persist": "session" },
            })),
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
            "once" => Ok(accept(params)),
            "always" => {
                tracing::warn!(
                    "codex browser_auth offers no session decision; declining instead of approximating"
                );
                Ok(decline(params))
            }
            "reject" => Ok(decline(params)),
            other => Err(unknown_reply(other)),
        }),
        // Device verification needs the host's proof; cola can only refuse it.
        "user_verification" => Some(match reply {
            "once" | "always" => {
                tracing::warn!("codex user_verification cannot be completed from cola; declining instead");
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

/// The accept frame for a browser authorization, with the same challenge
/// correlation.
fn accept(params: &Value) -> Value {
    let mut result = json!({ "action": "accept" });
    if let Some(challenge) = browser_auth_challenge(params) {
        result["_meta"] = json!({ "browser_auth_challenge_id": challenge });
    }
    result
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
    #[serde(default)]
    url: Option<String>,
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
    connector_name: Option<&'a str>,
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
            connector_name: text("connector_name"),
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

    /// Whether the request offers a session-scoped "always" decision.
    fn offers_session_persist(&self) -> bool {
        match self.persist {
            Some(Value::String(mode)) => mode == "session",
            Some(Value::Array(modes)) => modes.iter().any(|mode| mode.as_str() == Some("session")),
            _ => false,
        }
    }
}

/// The bound on a `tool_params` summary projected onto a permission target.
/// The card exists to identify the call, not to echo an argument payload — a
/// `tool_params` can carry a path, a URL or a credential-adjacent value.
const TOOL_PARAMS_SUMMARY_MAX: usize = 700;

fn permission_from_elicitation(
    elicitation: &Elicitation,
    meta: &ElicitationMeta<'_>,
) -> Option<PermissionRequest> {
    match meta.approval_kind {
        Some("mcp_tool_call") => Some(permission_from_mcp_tool_call(elicitation, meta)),
        // Browser sign-in belongs to the host's browser broker: the credential
        // form cannot be collected on a shared card, and the flow cannot be
        // completed from Feishu. The card says so and offers only reject.
        Some("browser_auth") => Some(permission_from_browser_auth(elicitation, meta)),
        // Device verification likewise needs the host's proof (`challenge`).
        _ if elicitation.mode == "openai/userVerification" => {
            Some(permission_from_user_verification(elicitation))
        }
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
        meta.offers_session_persist(),
    );
    // The operator's decision (2026-11-30, #1094): `/autoaccept` covers MCP
    // tool calls like any other permission, so the card keeps the ordinary
    // once/always/reject and Auto-Accept controls.
    request.decision = PermissionDecision::Ordinary;
    request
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
        false,
    );
    // Approving here only lets the host's browser broker start the sign-in;
    // the credential/flow itself stays on the host. The decision is still the
    // user's, so `/autoaccept` does not answer a browser authorization.
    request.decision = PermissionDecision::Explicit;
    request
}

fn permission_from_user_verification(elicitation: &Elicitation) -> PermissionRequest {
    let reason = [&elicitation.description, &elicitation.title, &elicitation.message]
        .into_iter()
        .find(|text| !text.trim().is_empty())
        .cloned();
    let headline = (!elicitation.title.trim().is_empty() && elicitation.title != elicitation.description)
        .then(|| elicitation.title.clone());
    let mut request = permission(
        "",
        &elicitation.thread_id,
        "user_verification",
        Vec::new(),
        metadata(&[("reason", reason), ("description", headline)]),
        false,
    );
    request.decision = PermissionDecision::DenyOnly;
    request
}

/// A bounded, one-line summary of a tool call's arguments. The rendered
/// display params are preferred (they are already the wire's human shape);
/// the raw JSON is the fallback.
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
                let value = entry.get("value")?;
                let value = value
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| value.to_string());
                Some(format!("{label}: {value}"))
            })
            .collect();
        if !lines.is_empty() {
            return Some(clip_tool_params(&lines.join(", ")));
        }
    }
    let params = meta.tool_params.filter(|params| !params.is_null())?;
    Some(clip_tool_params(&params.to_string()))
}

fn clip_tool_params(text: &str) -> String {
    if text.chars().count() <= TOOL_PARAMS_SUMMARY_MAX {
        return text.to_string();
    }
    let mut clipped: String = text.chars().take(TOOL_PARAMS_SUMMARY_MAX).collect();
    clipped.push('…');
    clipped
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
    if elicitation.mode == "url" {
        let _ = (&elicitation.url, &elicitation.elicitation_id);
        return None;
    }
    let openai_form = matches!(elicitation.mode.as_str(), "openai/form" | "openaiForm");
    // An approval cola does not know how to project is still shown, never
    // declined behind a peer client's back.
    if meta.privileged() {
        return Some(action_required_question(elicitation));
    }
    let Some(schema) = elicitation.requested_schema.as_ref() else {
        return openai_form.then(|| action_required_question(elicitation));
    };
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return openai_form.then(|| action_required_question(elicitation));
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
            return openai_form.then(|| action_required_question(elicitation));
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
        url: None,
        secret,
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
