//! Prompt attachment mapping to ACP content blocks according to the agent's
//! negotiated `promptCapabilities` (ADR-0147 decision 5, ticket #1599).

use base64::Engine;
use serde_json::{Value, json};

use crate::backend::types::PromptFile;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PromptCapabilities {
    pub(crate) image: bool,
    pub(crate) embedded_context: bool,
}

impl PromptCapabilities {
    pub(crate) fn from_agent_capabilities(agent_capabilities: &Value) -> Self {
        let capabilities = agent_capabilities.get("promptCapabilities");
        let flag = |key: &str| {
            capabilities
                .and_then(|capabilities| capabilities.get(key))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        Self {
            image: flag("image"),
            embedded_context: flag("embeddedContext"),
        }
    }
}

pub(crate) fn prompt_blocks(
    text: &str,
    files: &[PromptFile],
    capabilities: PromptCapabilities,
) -> Vec<Value> {
    let mut blocks = Vec::with_capacity(files.len() + 1);
    blocks.push(json!({ "type": "text", "text": text }));
    for file in files {
        if let Some(block) = attachment_block(file, capabilities) {
            blocks.push(block);
        }
    }
    blocks
}

fn attachment_block(file: &PromptFile, capabilities: PromptCapabilities) -> Option<Value> {
    let mime = file.mime.trim();
    let normalized = mime.to_ascii_lowercase();
    if normalized.starts_with("audio/") {
        return None;
    }
    if normalized.starts_with("image/") && capabilities.image {
        return Some(json!({
            "type": "image",
            "data": file.data_base64,
            "mimeType": mime,
        }));
    }
    if normalized.starts_with("text/")
        && capabilities.embedded_context
        && let Some(text) = decode_text(file)
    {
        return Some(json!({
            "type": "resource",
            "resource": {
                "uri": data_uri(file, mime),
                "mimeType": mime,
                "text": text,
            },
        }));
    }
    Some(resource_link(file, mime))
}

fn decode_text(file: &PromptFile) -> Option<String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&file.data_base64)
        .ok()?;
    String::from_utf8(bytes).ok()
}

fn data_uri(file: &PromptFile, mime: &str) -> String {
    format!("data:{mime};base64,{}", file.data_base64)
}

fn resource_link(file: &PromptFile, mime: &str) -> Value {
    let name = file
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if mime.is_empty() {
                "attachment".to_string()
            } else {
                mime.to_string()
            }
        });
    let mut block = json!({
        "type": "resource_link",
        "uri": data_uri(file, mime),
        "name": name,
    });
    if !mime.is_empty() {
        block["mimeType"] = json!(mime);
    }
    block
}
