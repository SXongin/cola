//! ACP elicitation decoding and form validation (ADR-0147, ticket #1596).
//!
//! `elicitation/create` carries either a flat JSON-schema form or a URL
//! consent request. Support is advertised for both modes; any other mode is
//! refused with JSON-RPC Invalid params. Submitted form answers are validated
//! against the requested schema before the client replies `accept`.

use serde_json::{Map, Value, json};

use crate::backend::types::{
    FormAnswer, FormFieldKind, FormValue, QuestionInfo, QuestionOption, UncollectableReason,
};

use super::transport::RpcError;

/// One decoded `elicitation/create` request.
#[derive(Debug, Clone)]
pub(crate) struct ParsedElicitation {
    pub(crate) message: String,
    pub(crate) scope: ElicitationScope,
    pub(crate) mode: ElicitationKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ElicitationScope {
    Session(String),
    Request(Option<String>),
}

#[derive(Debug, Clone)]
pub(crate) enum ElicitationKind {
    Form(FormSchema),
    Url { elicitation_id: String, url: String },
}

/// The flat form schema accepted by ACP elicitation.
#[derive(Debug, Clone)]
pub(crate) struct FormSchema {
    pub(crate) fields: Vec<FormField>,
}

#[derive(Debug, Clone)]
pub(crate) struct FormField {
    pub(crate) info: QuestionInfo,
    constraint: FieldConstraint,
}

#[derive(Debug, Clone)]
enum FieldConstraint {
    String {
        min_length: Option<usize>,
        max_length: Option<usize>,
        values: Option<Vec<String>>,
    },
    Number {
        minimum: Option<f64>,
        maximum: Option<f64>,
        values: Option<Vec<f64>>,
    },
    Integer {
        minimum: Option<IntegerBound>,
        maximum: Option<IntegerBound>,
        values: Option<Vec<i64>>,
    },
    Boolean {
        values: Option<Vec<bool>>,
    },
    Multiselect {
        values: Vec<String>,
        min_items: Option<usize>,
        max_items: Option<usize>,
    },
}

impl FieldConstraint {
    fn kind(&self) -> FormFieldKind {
        match self {
            Self::String { .. } => FormFieldKind::String,
            Self::Number { .. } => FormFieldKind::Number,
            Self::Integer { .. } => FormFieldKind::Integer,
            Self::Boolean { .. } => FormFieldKind::Boolean,
            Self::Multiselect { .. } => FormFieldKind::Multiselect,
        }
    }
}

/// `i64::MIN` as an f64 (`-2^63`): the inclusive lower edge of the integer
/// range for fractional-bound threshold clamping.
const INTEGER_MIN_F64: f64 = -9_223_372_036_854_775_808.0;
/// The exclusive upper edge (`2^63`) for fractional-bound threshold clamping.
const INTEGER_LIMIT_F64: f64 = 9_223_372_036_854_775_808.0;

/// One numeric integer-schema bound: exact integer JSON values stay `i128` so
/// bounds above 2^53 compare without f64 rounding; fractional (or otherwise
/// float-parsed) bounds use floor/ceil integer thresholds with saturation.
#[derive(Debug, Clone, Copy)]
enum IntegerBound {
    Exact(i128),
    Float(f64),
}

impl IntegerBound {
    fn violates_minimum(self, integer: i64) -> bool {
        match self {
            Self::Exact(bound) => (integer as i128) < bound,
            Self::Float(bound) => {
                let threshold = bound.ceil();
                if threshold <= INTEGER_MIN_F64 {
                    false
                } else if threshold >= INTEGER_LIMIT_F64 {
                    true
                } else {
                    integer < threshold as i64
                }
            }
        }
    }

    fn violates_maximum(self, integer: i64) -> bool {
        match self {
            Self::Exact(bound) => (integer as i128) > bound,
            Self::Float(bound) => {
                let threshold = bound.floor();
                if threshold < INTEGER_MIN_F64 {
                    true
                } else if threshold >= INTEGER_LIMIT_F64 {
                    false
                } else {
                    integer > threshold as i64
                }
            }
        }
    }
}

impl std::fmt::Display for IntegerBound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exact(bound) => write!(f, "{bound}"),
            Self::Float(bound) => write!(f, "{bound}"),
        }
    }
}

fn invalid(detail: impl Into<String>) -> RpcError {
    RpcError::invalid_params(detail)
}

/// Decode one `elicitation/create` params object. Unknown modes, malformed
/// schemas and invalid URLs are refused with `-32602`.
pub(crate) fn decode(params: &Value) -> Result<ParsedElicitation, RpcError> {
    let object = params
        .as_object()
        .ok_or_else(|| invalid("elicitation/create params must be a JSON object"))?;
    let message = object
        .get("message")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("elicitation/create requires a string `message`"))?
        .to_string();
    let scope = parse_scope(object)?;
    let mode_name = object
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("elicitation/create requires a string `mode`"))?;
    let mode = match mode_name {
        "form" => ElicitationKind::Form(parse_form_schema(object.get("requestedSchema"))?),
        "url" => parse_url_mode(object)?,
        other => {
            return Err(invalid(format!(
                "elicitation mode `{other}` is not advertised; supported modes are `form` and `url`"
            )));
        }
    };
    Ok(ParsedElicitation { message, scope, mode })
}

fn parse_scope(object: &Map<String, Value>) -> Result<ElicitationScope, RpcError> {
    match object.get("sessionId") {
        Some(Value::String(session_id)) if !session_id.is_empty() => {
            return Ok(ElicitationScope::Session(session_id.clone()));
        }
        Some(Value::Null) | None => {}
        Some(Value::String(_)) => {
            return Err(invalid("elicitation `sessionId` must not be empty"));
        }
        Some(_) => {
            return Err(invalid("elicitation `sessionId` must be a string"));
        }
    }
    let request_id = match object.get("requestId") {
        Some(Value::String(id)) if !id.is_empty() => Some(id.clone()),
        Some(Value::String(_)) => return Err(invalid("elicitation `requestId` must not be empty")),
        Some(Value::Number(number)) => Some(number.to_string()),
        Some(Value::Null) | None => None,
        Some(_) => return Err(invalid("elicitation `requestId` must be a string or number")),
    };
    Ok(ElicitationScope::Request(request_id))
}

fn parse_url_mode(object: &Map<String, Value>) -> Result<ElicitationKind, RpcError> {
    let raw_url = object
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("URL elicitation requires a string `url`"))?;
    let parsed = url::Url::parse(raw_url)
        .map_err(|error| invalid(format!("URL elicitation `url` is invalid: {error}")))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none_or(str::is_empty) {
        return Err(invalid(
            "URL elicitation `url` must be an absolute http(s) URL with a host",
        ));
    }
    let elicitation_id = object
        .get("elicitationId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| invalid("URL elicitation requires a non-empty string `elicitationId`"))?
        .to_string();
    let url = normalized_url(&parsed, raw_url);
    if !crate::feishu::card::question::url_elicitation_displayable(&url) {
        return Err(invalid(
            "URL elicitation `url` is too long to display in full on the consent card",
        ));
    }
    Ok(ElicitationKind::Url { elicitation_id, url })
}

/// Store the URL parser's normalized form so control characters, whitespace or
/// injection bytes never reach the card, while preserving an explicit default
/// port the serializer would otherwise drop.
fn normalized_url(parsed: &url::Url, raw_url: &str) -> String {
    let normalized = parsed.as_str();
    let default_port = parsed.port_or_known_default();
    let explicit = crate::backend::parsing::explicit_url_port(raw_url);
    if parsed.port().is_none()
        && let Some(port) = explicit
        && Some(port) == default_port
        && let Some(scheme_end) = normalized.find("://")
    {
        let authority_start = scheme_end + 3;
        let authority_end = normalized[authority_start..]
            .find(['/', '?', '#'])
            .map(|index| authority_start + index)
            .unwrap_or(normalized.len());
        return format!(
            "{}:{port}{}",
            &normalized[..authority_end],
            &normalized[authority_end..]
        );
    }
    normalized.to_string()
}

fn parse_form_schema(schema: Option<&Value>) -> Result<FormSchema, RpcError> {
    let schema = schema
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("form elicitation requires an object `requestedSchema`"))?;
    if let Some(kind) = schema.get("type")
        && kind.as_str() != Some("object")
    {
        return Err(invalid(
            "form elicitation `requestedSchema` must be an object schema",
        ));
    }
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .filter(|properties| !properties.is_empty())
        .ok_or_else(|| invalid("form elicitation schema must declare at least one property"))?;
    let required: Vec<String> = match schema.get("required") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| invalid("form schema `required` entries must be strings"))
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(invalid("form schema `required` must be an array of strings")),
    };
    let mut fields = Vec::with_capacity(properties.len());
    for (name, raw) in properties {
        if name.is_empty() {
            return Err(invalid("form schema property names must not be empty"));
        }
        let raw = raw
            .as_object()
            .ok_or_else(|| invalid(format!("form schema property `{name}` must be an object")))?;
        let field = parse_field(name, raw, required.iter().any(|key| key == name))
            .map_err(|detail| invalid(format!("form schema property `{name}`: {detail}")))?;
        fields.push(field);
    }
    for key in &required {
        if !properties.contains_key(key) {
            return Err(invalid(format!(
                "form schema `required` names unknown property `{key}`"
            )));
        }
    }
    Ok(FormSchema { fields })
}

fn parse_field(name: &str, raw: &Map<String, Value>, required: bool) -> Result<FormField, String> {
    let kind_name = raw
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing string `type`".to_string())?;
    let title = raw
        .get("title")
        .and_then(Value::as_str)
        .filter(|title| !title.is_empty())
        .unwrap_or(name);
    let description = raw
        .get("description")
        .and_then(Value::as_str)
        .filter(|description| !description.is_empty());
    let question = description.unwrap_or(title).to_string();
    let secret = raw
        .get("format")
        .and_then(Value::as_str)
        .is_some_and(|format| matches!(format, "password" | "secret"));

    let (constraint, options, custom, default_value) = match kind_name {
        "string" => parse_string_field(raw)?,
        "number" => parse_number_field(raw)?,
        "integer" => parse_integer_field(raw)?,
        "boolean" => parse_boolean_field(raw)?,
        "array" => parse_multiselect_field(raw)?,
        other => {
            return Err(format!(
                "unsupported property type `{other}`; only flat primitive and enum fields are supported"
            ));
        }
    };
    let kind = constraint.kind();
    let min_length = match &constraint {
        FieldConstraint::String { min_length, .. } => *min_length,
        _ => None,
    };
    let allow_empty_required = required
        && matches!(&constraint, FieldConstraint::String { .. })
        && min_length.is_none_or(|min| min == 0);
    let info = QuestionInfo {
        key: name.to_string(),
        question,
        header: title.to_string(),
        kind,
        options,
        custom: Some(custom),
        required,
        min_length,
        allow_empty_required,
        url: None,
        default_value,
        accept_blank_submit: true,
        secret,
    };
    Ok(FormField { info, constraint })
}

fn parse_number_field(
    raw: &Map<String, Value>,
) -> Result<(FieldConstraint, Vec<QuestionOption>, bool, Option<FormValue>), String> {
    let minimum = optional_f64(raw, "minimum")?;
    let maximum = optional_f64(raw, "maximum")?;
    let values = parse_number_values(raw)?;
    let default_value = match raw.get("default") {
        None | Some(Value::Null) => None,
        Some(value) => Some(FormValue::Number(
            value
                .as_f64()
                .filter(|number| number.is_finite())
                .ok_or_else(|| "number default must be a finite number".to_string())?,
        )),
    };
    if let Some(number) = default_value.as_ref().and_then(|value| match value {
        FormValue::Number(number) => Some(*number),
        _ => None,
    }) {
        if let Some(values) = &values
            && !values.contains(&number)
        {
            return Err("number default is not one of the allowed values".to_string());
        }
        if minimum.is_some_and(|min| number < min) {
            return Err(format!("number default is below the minimum {minimum:?}"));
        }
        if maximum.is_some_and(|max| number > max) {
            return Err(format!("number default is above the maximum {maximum:?}"));
        }
    }
    Ok((
        FieldConstraint::Number {
            minimum,
            maximum,
            values,
        },
        Vec::new(),
        false,
        default_value,
    ))
}

fn parse_integer_field(
    raw: &Map<String, Value>,
) -> Result<(FieldConstraint, Vec<QuestionOption>, bool, Option<FormValue>), String> {
    let minimum = optional_integer_bound(raw, "minimum")?;
    let maximum = optional_integer_bound(raw, "maximum")?;
    let values = parse_integer_values(raw)?;
    let default_value = match raw.get("default") {
        None | Some(Value::Null) => None,
        Some(value) => Some(FormValue::Integer(
            value
                .as_i64()
                .ok_or_else(|| "integer default must be an integer".to_string())?,
        )),
    };
    if let Some(integer) = default_value.as_ref().and_then(|value| match value {
        FormValue::Integer(integer) => Some(*integer),
        _ => None,
    }) {
        if let Some(values) = &values
            && !values.contains(&integer)
        {
            return Err("integer default is not one of the allowed values".to_string());
        }
        if let Some(min) = minimum
            && min.violates_minimum(integer)
        {
            return Err(format!("integer default is below the minimum {min}"));
        }
        if let Some(max) = maximum
            && max.violates_maximum(integer)
        {
            return Err(format!("integer default is above the maximum {max}"));
        }
    }
    Ok((
        FieldConstraint::Integer {
            minimum,
            maximum,
            values,
        },
        Vec::new(),
        false,
        default_value,
    ))
}

fn parse_boolean_field(
    raw: &Map<String, Value>,
) -> Result<(FieldConstraint, Vec<QuestionOption>, bool, Option<FormValue>), String> {
    let values = parse_boolean_values(raw)?;
    let default_value = match raw.get("default") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(value)) => Some(FormValue::Bool(*value)),
        Some(_) => return Err("boolean default must be a boolean".to_string()),
    };
    if let Some(flag) = default_value.as_ref().and_then(|value| match value {
        FormValue::Bool(flag) => Some(*flag),
        _ => None,
    }) && let Some(values) = &values
        && !values.contains(&flag)
    {
        return Err("boolean default is not one of the allowed values".to_string());
    }
    Ok((
        FieldConstraint::Boolean { values },
        Vec::new(),
        false,
        default_value,
    ))
}

fn parse_string_field(
    raw: &Map<String, Value>,
) -> Result<(FieldConstraint, Vec<QuestionOption>, bool, Option<FormValue>), String> {
    let min_length = optional_usize(raw, "minLength")?;
    let max_length = optional_usize(raw, "maxLength")?;
    let options = parse_enum_options(raw)?;
    let values = if options.is_empty() {
        None
    } else {
        Some(
            options
                .iter()
                .map(|option| option.value.clone())
                .collect::<Vec<_>>(),
        )
    };
    if options.is_empty() && raw.get("enum").is_some() {
        return Err("string `enum` must list at least one value".to_string());
    }
    if options.is_empty() && raw.get("oneOf").is_some() {
        return Err("string `oneOf` must list at least one option".to_string());
    }
    let custom = options.is_empty();
    let default_value = match raw.get("default") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => {
            if let Some(values) = &values
                && !values.contains(value)
            {
                return Err("string default is not one of the allowed values".to_string());
            }
            Some(FormValue::Text(value.clone()))
        }
        Some(_) => return Err("string default must be a string".to_string()),
    };
    Ok((
        FieldConstraint::String {
            min_length,
            max_length,
            values,
        },
        options,
        custom,
        default_value,
    ))
}

fn parse_multiselect_field(
    raw: &Map<String, Value>,
) -> Result<(FieldConstraint, Vec<QuestionOption>, bool, Option<FormValue>), String> {
    let items = raw
        .get("items")
        .and_then(Value::as_object)
        .ok_or_else(|| "array property requires an object `items` schema".to_string())?;
    let options = parse_enum_options(items)?;
    if options.is_empty() {
        return Err("array property requires a string enum in `items`".to_string());
    }
    let min_items = optional_usize(raw, "minItems")?;
    let max_items = optional_usize(raw, "maxItems")?;
    let values: Vec<String> = options.iter().map(|option| option.value.clone()).collect();
    let default_value = match raw.get("default") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            let mut selected = Vec::with_capacity(items.len());
            for item in items {
                let value = item
                    .as_str()
                    .ok_or_else(|| "array default entries must be strings".to_string())?;
                if !values.contains(&value.to_string()) {
                    return Err("array default contains a value outside the enum".to_string());
                }
                selected.push(value.to_string());
            }
            Some(FormValue::List(selected))
        }
        Some(_) => return Err("array default must be an array of strings".to_string()),
    };
    Ok((
        FieldConstraint::Multiselect {
            values,
            min_items,
            max_items,
        },
        options,
        false,
        default_value,
    ))
}

fn parse_enum_options(raw: &Map<String, Value>) -> Result<Vec<QuestionOption>, String> {
    if let Some(entries) = one_of_entries(raw, "string")? {
        let mut options = Vec::new();
        for entry in entries {
            let title = one_of_meta(entry, "title")?.filter(|title| !title.is_empty());
            let description = one_of_meta(entry, "description")?;
            if let Some(const_value) = entry.get("const") {
                let value = parse_string_scalar(const_value)?;
                if let Some(enumerated) = entry.get("enum") {
                    let allowed = parse_string_array(enumerated)?;
                    if !allowed.contains(&value) {
                        return Err("`oneOf` entry `const` is not in its `enum`".to_string());
                    }
                }
                let label = title.clone().unwrap_or_else(|| value.clone());
                options.push(QuestionOption {
                    value,
                    label,
                    description: description.unwrap_or_default(),
                });
            } else if let Some(enumerated) = entry.get("enum") {
                let values = parse_string_array(enumerated)?;
                let single = values.len() == 1;
                for value in values {
                    options.push(QuestionOption {
                        value: value.clone(),
                        label: if single {
                            title.clone().unwrap_or(value)
                        } else {
                            value
                        },
                        description: description.clone().unwrap_or_default(),
                    });
                }
            }
        }
        if options.is_empty() {
            return Err("string `oneOf` must list at least one option".to_string());
        }
        return Ok(options);
    }
    if let Some(enumerated) = raw.get("enum") {
        let values = parse_string_array(enumerated)?;
        return Ok(values
            .into_iter()
            .map(|value| QuestionOption {
                value: value.clone(),
                label: value,
                description: String::new(),
            })
            .collect());
    }
    Ok(Vec::new())
}

fn one_of_entries<'a>(
    raw: &'a Map<String, Value>,
    type_name: &str,
) -> Result<Option<Vec<&'a Map<String, Value>>>, String> {
    let Some(one_of) = raw.get("oneOf") else {
        return Ok(None);
    };
    if raw.get("enum").is_some() {
        return Err(format!(
            "{type_name} schema cannot declare both `enum` and `oneOf`"
        ));
    }
    let entries = one_of
        .as_array()
        .ok_or_else(|| "`oneOf` must be an array".to_string())?;
    if entries.is_empty() {
        return Err(format!("{type_name} `oneOf` must list at least one option"));
    }
    let mut parsed = Vec::with_capacity(entries.len());
    for entry in entries {
        let object = entry
            .as_object()
            .ok_or_else(|| "`oneOf` entries must be objects".to_string())?;
        if !object.contains_key("const") && !object.contains_key("enum") {
            return Err("`oneOf` entry requires `const` or `enum`".to_string());
        }
        for key in object.keys() {
            match key.as_str() {
                "const" | "enum" | "title" | "description" => {}
                "type" => {
                    let entry_type = object
                        .get("type")
                        .and_then(Value::as_str)
                        .ok_or_else(|| "`oneOf` entry `type` must be a string".to_string())?;
                    if entry_type != type_name && !(type_name == "number" && entry_type == "integer") {
                        return Err(format!(
                            "`oneOf` entry type `{entry_type}` does not match `{type_name}`"
                        ));
                    }
                }
                other => return Err(format!("unsupported `oneOf` entry key `{other}`")),
            }
        }
        parsed.push(object);
    }
    Ok(Some(parsed))
}

fn one_of_meta(entry: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match entry.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(format!("`oneOf` entry `{key}` must be a string")),
    }
}

fn parse_string_scalar(value: &Value) -> Result<String, String> {
    value
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| "string `enum` entries must be strings".to_string())
}

fn parse_string_array(value: &Value) -> Result<Vec<String>, String> {
    let entries = value
        .as_array()
        .ok_or_else(|| "`enum` must be an array".to_string())?;
    if entries.is_empty() {
        return Err("string `enum` must list at least one value".to_string());
    }
    entries
        .iter()
        .map(parse_string_scalar)
        .collect::<Result<Vec<_>, _>>()
}

fn parse_number_scalar(value: &Value) -> Result<f64, String> {
    value
        .as_f64()
        .filter(|number| number.is_finite())
        .ok_or_else(|| "number values must be finite numbers".to_string())
}

fn parse_number_array(value: &Value) -> Result<Vec<f64>, String> {
    let entries = value
        .as_array()
        .ok_or_else(|| "`enum` must be an array".to_string())?;
    if entries.is_empty() {
        return Err("number `enum` must list at least one value".to_string());
    }
    entries
        .iter()
        .map(parse_number_scalar)
        .collect::<Result<Vec<_>, _>>()
}

fn parse_integer_scalar(value: &Value) -> Result<i64, String> {
    value
        .as_i64()
        .ok_or_else(|| "integer values must be integers".to_string())
}

fn parse_integer_array(value: &Value) -> Result<Vec<i64>, String> {
    let entries = value
        .as_array()
        .ok_or_else(|| "`enum` must be an array".to_string())?;
    if entries.is_empty() {
        return Err("integer `enum` must list at least one value".to_string());
    }
    entries
        .iter()
        .map(parse_integer_scalar)
        .collect::<Result<Vec<_>, _>>()
}

fn parse_boolean_scalar(value: &Value) -> Result<bool, String> {
    value
        .as_bool()
        .ok_or_else(|| "boolean values must be booleans".to_string())
}

fn parse_boolean_array(value: &Value) -> Result<Vec<bool>, String> {
    let entries = value
        .as_array()
        .ok_or_else(|| "`enum` must be an array".to_string())?;
    if entries.is_empty() {
        return Err("boolean `enum` must list at least one value".to_string());
    }
    entries
        .iter()
        .map(parse_boolean_scalar)
        .collect::<Result<Vec<_>, _>>()
}

fn parse_number_values(raw: &Map<String, Value>) -> Result<Option<Vec<f64>>, String> {
    let Some(entries) = one_of_entries(raw, "number")? else {
        let Some(enumerated) = raw.get("enum") else {
            return Ok(None);
        };
        return parse_number_array(enumerated).map(Some);
    };
    let mut values = Vec::new();
    for entry in entries {
        if let Some(const_value) = entry.get("const") {
            let value = parse_number_scalar(const_value)?;
            if let Some(enumerated) = entry.get("enum") {
                let allowed = parse_number_array(enumerated)?;
                if !allowed.contains(&value) {
                    return Err("`oneOf` entry `const` is not in its `enum`".to_string());
                }
            }
            values.push(value);
        } else if let Some(enumerated) = entry.get("enum") {
            values.extend(parse_number_array(enumerated)?);
        }
    }
    if values.is_empty() {
        return Err("number `oneOf` must list at least one allowed value".to_string());
    }
    Ok(Some(values))
}

fn parse_integer_values(raw: &Map<String, Value>) -> Result<Option<Vec<i64>>, String> {
    let Some(entries) = one_of_entries(raw, "integer")? else {
        let Some(enumerated) = raw.get("enum") else {
            return Ok(None);
        };
        return parse_integer_array(enumerated).map(Some);
    };
    let mut values = Vec::new();
    for entry in entries {
        if let Some(const_value) = entry.get("const") {
            let value = parse_integer_scalar(const_value)?;
            if let Some(enumerated) = entry.get("enum") {
                let allowed = parse_integer_array(enumerated)?;
                if !allowed.contains(&value) {
                    return Err("`oneOf` entry `const` is not in its `enum`".to_string());
                }
            }
            values.push(value);
        } else if let Some(enumerated) = entry.get("enum") {
            values.extend(parse_integer_array(enumerated)?);
        }
    }
    if values.is_empty() {
        return Err("integer `oneOf` must list at least one allowed value".to_string());
    }
    Ok(Some(values))
}

fn parse_boolean_values(raw: &Map<String, Value>) -> Result<Option<Vec<bool>>, String> {
    let Some(entries) = one_of_entries(raw, "boolean")? else {
        let Some(enumerated) = raw.get("enum") else {
            return Ok(None);
        };
        return parse_boolean_array(enumerated).map(Some);
    };
    let mut values = Vec::new();
    for entry in entries {
        if let Some(const_value) = entry.get("const") {
            let value = parse_boolean_scalar(const_value)?;
            if let Some(enumerated) = entry.get("enum") {
                let allowed = parse_boolean_array(enumerated)?;
                if !allowed.contains(&value) {
                    return Err("`oneOf` entry `const` is not in its `enum`".to_string());
                }
            }
            values.push(value);
        } else if let Some(enumerated) = entry.get("enum") {
            values.extend(parse_boolean_array(enumerated)?);
        }
    }
    if values.is_empty() {
        return Err("boolean `oneOf` must list at least one allowed value".to_string());
    }
    Ok(Some(values))
}

fn optional_f64(object: &Map<String, Value>, key: &str) -> Result<Option<f64>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_f64()
            .filter(|number| number.is_finite())
            .map(Some)
            .ok_or_else(|| format!("`{key}` must be a finite number")),
    }
}

fn optional_integer_bound(object: &Map<String, Value>, key: &str) -> Result<Option<IntegerBound>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let number = value
                .as_number()
                .ok_or_else(|| format!("`{key}` must be a finite number"))?;
            if let Some(integer) = number.as_i128() {
                return Ok(Some(IntegerBound::Exact(integer)));
            }
            let float = number
                .as_f64()
                .filter(|number| number.is_finite())
                .ok_or_else(|| format!("`{key}` must be a finite number"))?;
            Ok(Some(IntegerBound::Float(float)))
        }
    }
}

fn optional_usize(object: &Map<String, Value>, key: &str) -> Result<Option<usize>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| format!("`{key}` must be a non-negative integer")),
    }
}

fn form_value_json(value: &FormValue) -> Result<Value, String> {
    match value {
        FormValue::Text(text) => Ok(Value::String(text.clone())),
        FormValue::Number(number) => serde_json::Number::from_f64(*number)
            .map(Value::Number)
            .ok_or_else(|| "number is not a finite JSON value".to_string()),
        FormValue::Integer(integer) => Ok(json!(integer)),
        FormValue::Bool(flag) => Ok(Value::Bool(*flag)),
        FormValue::List(values) => Ok(json!(values)),
    }
}

fn validate_field_value(field: &FormField, value: &FormValue) -> Result<Value, String> {
    match &field.constraint {
        FieldConstraint::String {
            min_length,
            max_length,
            values,
        } => validate_string_value(*min_length, *max_length, values.as_deref(), value),
        FieldConstraint::Number {
            minimum,
            maximum,
            values,
        } => validate_number_value(*minimum, *maximum, values.as_deref(), value),
        FieldConstraint::Integer {
            minimum,
            maximum,
            values,
        } => validate_integer_value(*minimum, *maximum, values.as_deref(), value),
        FieldConstraint::Boolean { values } => validate_boolean_value(values.as_deref(), value),
        FieldConstraint::Multiselect {
            values,
            min_items,
            max_items,
        } => validate_multiselect_value(values, *min_items, *max_items, value),
    }
}

fn validate_string_value(
    min_length: Option<usize>,
    max_length: Option<usize>,
    values: Option<&[String]>,
    value: &FormValue,
) -> Result<Value, String> {
    let FormValue::Text(text) = value else {
        return Err("expected a string".to_string());
    };
    if let Some(values) = values
        && !values.contains(text)
    {
        return Err(format!("`{text}` is not one of the allowed values"));
    }
    let length = text.chars().count();
    if min_length.is_some_and(|min| length < min) {
        return Err(format!(
            "string is shorter than {} characters",
            min_length.unwrap()
        ));
    }
    if max_length.is_some_and(|max| length > max) {
        return Err(format!(
            "string is longer than {} characters",
            max_length.unwrap()
        ));
    }
    Ok(Value::String(text.clone()))
}

fn validate_number_value(
    minimum: Option<f64>,
    maximum: Option<f64>,
    values: Option<&[f64]>,
    value: &FormValue,
) -> Result<Value, String> {
    let FormValue::Number(number) = value else {
        return Err("expected a number".to_string());
    };
    if !number.is_finite() {
        return Err("number must be finite".to_string());
    }
    if let Some(values) = values
        && !values.contains(number)
    {
        return Err(format!("`{number}` is not one of the allowed values"));
    }
    if minimum.is_some_and(|min| *number < min) {
        return Err(format!("number is below the minimum {minimum:?}"));
    }
    if maximum.is_some_and(|max| *number > max) {
        return Err(format!("number is above the maximum {maximum:?}"));
    }
    form_value_json(value)
}

fn validate_integer_value(
    minimum: Option<IntegerBound>,
    maximum: Option<IntegerBound>,
    values: Option<&[i64]>,
    value: &FormValue,
) -> Result<Value, String> {
    let FormValue::Integer(integer) = value else {
        return Err("expected an integer".to_string());
    };
    if let Some(values) = values
        && !values.contains(integer)
    {
        return Err(format!("`{integer}` is not one of the allowed values"));
    }
    if let Some(min) = minimum
        && min.violates_minimum(*integer)
    {
        return Err(format!("integer is below the minimum {min}"));
    }
    if let Some(max) = maximum
        && max.violates_maximum(*integer)
    {
        return Err(format!("integer is above the maximum {max}"));
    }
    Ok(json!(integer))
}

fn validate_boolean_value(values: Option<&[bool]>, value: &FormValue) -> Result<Value, String> {
    let FormValue::Bool(flag) = value else {
        return Err("expected a boolean".to_string());
    };
    if let Some(values) = values
        && !values.contains(flag)
    {
        return Err(format!("`{flag}` is not one of the allowed values"));
    }
    Ok(Value::Bool(*flag))
}

fn validate_multiselect_value(
    values: &[String],
    min_items: Option<usize>,
    max_items: Option<usize>,
    value: &FormValue,
) -> Result<Value, String> {
    let FormValue::List(selected) = value else {
        return Err("expected a list of strings".to_string());
    };
    for value in selected {
        if !values.contains(value) {
            return Err(format!("`{value}` is not one of the allowed values"));
        }
    }
    if min_items.is_some_and(|min| selected.len() < min) {
        return Err(format!("expected at least {} selections", min_items.unwrap()));
    }
    if max_items.is_some_and(|max| selected.len() > max) {
        return Err(format!("expected at most {} selections", max_items.unwrap()));
    }
    Ok(json!(selected))
}

/// Validate keyed answers against the form schema and build the JSON content
/// object for an `accept` reply. Optional unanswered fields with a declared
/// default contribute their default; required missing or ill-typed answers are
/// refused so the agent never receives content that violates its schema.
pub(crate) fn accept_content(
    schema: &FormSchema,
    answers: &[FormAnswer],
) -> Result<Map<String, Value>, String> {
    let mut content = Map::new();
    for field in &schema.fields {
        let key = &field.info.key;
        let answer = answers.iter().rev().find(|answer| &answer.key == key);
        let value = match answer.and_then(|answer| answer.value.as_ref()) {
            Some(value) => {
                let validated = validate_field_value(field, value)
                    .map_err(|detail| format!("field `{key}`: {detail}"))?;
                Some(validated)
            }
            None => match &field.info.default_value {
                Some(default) => Some(
                    validate_field_value(field, default)
                        .map_err(|detail| format!("field `{key}` default: {detail}"))?,
                ),
                None => None,
            },
        };
        match value {
            Some(value) => {
                content.insert(key.clone(), value);
            }
            None if field.info.required => {
                return Err(format!("field `{key}` is required"));
            }
            None => {}
        }
    }
    Ok(content)
}

/// The secret marker of a form field; a secret-bearing form is rendered
/// decline-only on the shared card surface, matching every other elicitation.
pub(crate) fn secret_uncollectable(schema: &FormSchema) -> Option<UncollectableReason> {
    schema
        .fields
        .iter()
        .any(|field| field.info.secret)
        .then_some(UncollectableReason::SecretInput)
}
