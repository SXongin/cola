//! What a **rendered** card view (`user_card_content`) contributes to a Quoted
//! Context (#1302), and to a directly forwarded card on the receive path
//! (#1353): its prose, and the image keys a prompt can attach.
//!
//! The reader lives in the card layer because card JSON does: the element tags
//! come from [`ElementTag`], so a quote never re-derives the schema (ADR-0110
//! §1). One walker serves both card generations — a 2.0 view carries elements
//! under `body`, a 1.0 view carries them at the top level, and the 1.0 `div` /
//! `fields` prose sits under `text` / `fields`.

use super::element::{self, ElementTag};
use serde_json::Value;

/// What a rendered card view contributes to a prompt.
pub(crate) struct QuotedView {
    /// The served card's `schema` string: `"2.0"` for a Card JSON 2.0 view,
    /// `None` for a 1.0 card's view. The raw fallback rule keys on it (§5.2).
    pub schema: Option<String>,
    pub text: Option<String>,
    pub image_keys: Vec<String>,
}

/// Read the view once: the body's prose (document order, newline-joined, header
/// and controls excluded) and the image keys a quote can attach.
///
/// Folded panels are skipped: a turn card keeps its reasoning and tool detail
/// in `collapsible_panel`s, and the answer the user quoted is the body beside
/// them. A card whose only content is folded (a compaction row, a viewer) still
/// quotes that content rather than degrading to the placeholder.
pub(crate) fn quoted_view(view: &Value) -> QuotedView {
    let mut rendered = Rendered::default();
    if let Some(body) = body(view) {
        walk(body, &mut rendered, false);
        if rendered.prose.is_empty() && rendered.image_keys.is_empty() {
            walk(body, &mut rendered, true);
        }
    }
    let text = rendered.prose.join("\n");
    let text = text.trim();
    QuotedView {
        schema: view.get("schema").and_then(Value::as_str).map(str::to_string),
        text: (!text.is_empty()).then(|| text.to_string()),
        image_keys: rendered.image_keys,
    }
}

/// The element tree to walk: a 2.0 view's `body`, or a 1.0 view itself. A
/// 2.0 view missing its `body` is not a card body — walking the envelope would
/// read the header, which a quote never includes.
fn body(view: &Value) -> Option<&Value> {
    match view.get("body") {
        Some(body) => Some(body),
        None if view.get("schema").is_some() => None,
        None => Some(view),
    }
}

#[derive(Default)]
struct Rendered {
    prose: Vec<String>,
    image_keys: Vec<String>,
}

/// The marker an image element contributes; the same walk hands back the key a
/// quote downloads, so the marker never stands for an image that is missing.
const IMAGE_MARKER: &str = "[图片]";

fn walk(value: &Value, out: &mut Rendered, folded: bool) {
    let Some(object) = value.as_object() else {
        // A `fields` row is an array of field objects; a `text` value is an
        // object. The walk hands both shapes here, so arrays iterate.
        if let Some(items) = value.as_array() {
            for item in items {
                walk(item, out, folded);
            }
        }
        return;
    };
    match element::tag(value) {
        Some(ElementTag::Panel) if !folded => return,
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
                if !out.image_keys.iter().any(|seen| seen == key) {
                    out.image_keys.push(key.to_string());
                }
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
                walk(child, out, folded);
            }
        }
    }
    for key in ["text", "fields"] {
        if let Some(child) = object.get(key) {
            walk(child, out, folded);
        }
    }
}
