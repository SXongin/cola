//! What a **rendered** card view (`user_card_content`) contributes to a Quoted
//! Context (#1302): its prose, and the image keys a quote can attach.
//!
//! The reader lives in the card layer because card JSON does: the element tags
//! come from [`ElementTag`], so a quote never re-derives the schema (ADR-0110
//! §1). One walker serves both card generations — a 2.0 view carries elements
//! under `body`, a 1.0 view carries them at the top level, and the 1.0 `div` /
//! `fields` prose sits under `text` / `fields`.

use super::element::{self, ElementTag};
use serde_json::Value;

/// The body's prose in document order, joined by newlines. The header (a
/// state/title line) and control labels are never part of it — a quoted card
/// must read as its content, not as its chrome.
pub(crate) fn view_text(view: &Value) -> Option<String> {
    let mut rendered = Rendered::default();
    walk(view.get("body").unwrap_or(view), &mut rendered);
    let text = rendered.prose.join("\n");
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// The downloadable image keys in the view's body, in document order. A quote
/// attaches these beside the `[图片]` marker the same walk emits.
pub(crate) fn view_image_keys(view: &Value) -> Vec<String> {
    let mut rendered = Rendered::default();
    walk(view.get("body").unwrap_or(view), &mut rendered);
    rendered.image_keys
}

#[derive(Default)]
struct Rendered {
    prose: Vec<String>,
    image_keys: Vec<String>,
}

/// The marker an image element contributes; the same walk hands back the key a
/// quote downloads, so the marker never stands for an image that is missing.
const IMAGE_MARKER: &str = "[图片]";

fn walk(value: &Value, out: &mut Rendered) {
    let Some(object) = value.as_object() else {
        // A `fields` row is an array of field objects; a `text` value is an
        // object. The walk hands both shapes here, so arrays iterate.
        if let Some(items) = value.as_array() {
            for item in items {
                walk(item, out);
            }
        }
        return;
    };
    match element::tag(value) {
        Some(tag) if tag.is_prose() => {
            if let Some(content) = object.get("content").and_then(Value::as_str) {
                let content = content.trim();
                if !content.is_empty() {
                    out.prose.push(content.to_string());
                }
            }
            return;
        }
        Some(tag) if tag.is_control() => return,
        Some(ElementTag::Image) => {
            if let Some(key) = object
                .get("img_key")
                .and_then(Value::as_str)
                .filter(|key| !key.is_empty())
            {
                out.prose.push(IMAGE_MARKER.to_string());
                out.image_keys.push(key.to_string());
            }
            return;
        }
        _ => {}
    }
    // Containers: `elements` (column, collapsible_panel, note, a 1.0 `div`…)
    // and `columns` (column_set); a 1.0 `div`'s prose sits under `text`, a
    // `fields` row's under `fields`. Values of tags the schema does not know
    // are traversal-only: their prose is still reachable through these keys.
    for key in ["elements", "columns"] {
        if let Some(children) = object.get(key).and_then(Value::as_array) {
            for child in children {
                walk(child, out);
            }
        }
    }
    for key in ["text", "fields"] {
        if let Some(child) = object.get(key) {
            walk(child, out);
        }
    }
}
