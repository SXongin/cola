//! Rendered-card probes: text, buttons, tags, inputs and waiters.

use super::*;

/// Every visible text string on a card, in walk order: `content` fields
/// (markdown / plain_text, including nested panels) and `text` fields. Button
/// payloads (`value`) are not visible text and stay out, so an assertion on
/// rendered copy reads the card's structure instead of its JSON dump.
pub(crate) fn card_texts(card: &serde_json::Value) -> Vec<String> {
    fn walk(value: &serde_json::Value, out: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, v) in map {
                    match (key.as_str(), v.as_str()) {
                        ("content" | "text", Some(s)) => out.push(s.to_string()),
                        _ => walk(v, out),
                    }
                }
            }
            serde_json::Value::Array(items) => {
                for v in items {
                    walk(v, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(card, &mut out);
    out
}

/// A card's visible text joined by newlines — the structural counterpart of
/// `card.to_string()` for copy assertions.
pub(crate) fn card_text(card: &serde_json::Value) -> String {
    card_texts(card).join("\n")
}

/// Assert `needle` renders exactly `count` times across a split's two cards —
/// the outgoing card and its continuation — so a ledger fact (a completion
/// entry, a live row) can never be lost or duplicated across a handover
/// (ADR-0060, ticket #488). `count` is 0 for a fact that must not migrate.
pub(crate) fn assert_across_cards(cards: [&serde_json::Value; 2], needle: &str, count: usize) {
    let counts: Vec<usize> = cards
        .iter()
        .map(|card| card_text(card).matches(needle).count())
        .collect();
    assert_eq!(
        counts.iter().sum::<usize>(),
        count,
        "expected {needle:?} ×{count} across the outgoing/continuation cards, got {counts:?}"
    );
}

/// Every in-place PATCH the platform recorded for `message_id`, in call order —
/// so one card's own updates can be told apart from every other card's (the
/// harness serves one message id per send, so a scenario that must count
/// PATCHes per chain names each card itself).
pub(crate) async fn patches_to(platform: &RecordingPlatform, message_id: &str) -> Vec<serde_json::Value> {
    platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|call| match call {
            PlatformCall::UpdateMessage {
                message_id: mid,
                card,
            } if mid == message_id => Some(card.clone()),
            _ => None,
        })
        .collect()
}

/// Which recorded card updates [`wait_for_card_update`] checks.
#[derive(Clone, Copy)]
pub(crate) enum CardUpdates {
    /// Any update ever recorded — a side effect that happens (or happened).
    Any,
    /// Only the newest update — the card's current settled state.
    Latest,
}

/// Whether a card's header shows the terminal Done state (完成 / ✓).
pub(crate) fn card_is_done(card: &serde_json::Value) -> bool {
    let header = card_header(card);
    header.contains("完成") || header.contains("✓")
}

/// Every button element on a card, in walk order (buttons nest in column sets
/// and action blocks) — for assertions on a button's `value` payload or label
/// without string-matching the card's JSON dump.
pub(crate) fn card_buttons(card: &serde_json::Value) -> Vec<&serde_json::Value> {
    card_tags(card, ElementTag::Button)
}

/// The first button whose visible label is `label`, or starts with
/// `"{label} — "` when a description was appended to the label.
pub(crate) fn card_button_by_label<'a>(
    card: &'a serde_json::Value,
    label: &str,
) -> Option<&'a serde_json::Value> {
    card_buttons(card).into_iter().find(|button| {
        button["text"]["content"]
            .as_str()
            .is_some_and(|content| content == label || content.starts_with(&format!("{label} — ")))
    })
}

/// A button payload's keys, sorted: the wire contract a click carries,
/// independent of the JSON object's key order. Characterization tests pin this
/// set so a card-surface change cannot add or drop a routing key unnoticed.
pub(crate) fn value_keys(value: &serde_json::Value) -> Vec<&str> {
    let mut keys: Vec<&str> = value
        .as_object()
        .expect("a button value carries an object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    keys
}

/// The `value` of the first button on `card` whose `op` is `op`, optionally
/// narrowed to a `session_id`: the payload a click replays, for characterizing
/// its wire contract beside [`value_keys`].
pub(crate) fn click_value(card: &serde_json::Value, op: &str, session_id: Option<&str>) -> serde_json::Value {
    card_buttons(card)
        .into_iter()
        .find(|button| {
            button["value"]["op"] == op && session_id.is_none_or(|id| button["value"]["session_id"] == id)
        })
        .unwrap_or_else(|| panic!("no `{op}` button for session {session_id:?} on {card}"))["value"]
        .clone()
}

/// Every element anywhere on the card of `tag`, in document order — elements
/// nest in forms, panels and column sets, so a top-level scan misses most
/// controls. The shared typed walker: `tag` is an [`ElementTag`], so a test
/// cannot ask for a tag the schema does not have.
pub(crate) fn card_tags(card: &serde_json::Value, tag: ElementTag) -> Vec<&serde_json::Value> {
    fn walk<'a>(value: &'a serde_json::Value, tag: ElementTag, out: &mut Vec<&'a serde_json::Value>) {
        if crate::feishu::card::element::is(value, tag) {
            out.push(value);
        }
        match value {
            serde_json::Value::Object(map) => {
                for child in map.values() {
                    walk(child, tag, out);
                }
            }
            serde_json::Value::Array(items) => {
                for child in items {
                    walk(child, tag, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(card, tag, &mut out);
    out
}

/// Every `input` element anywhere on the card, in document order — the question
/// card's boxes sit inside its one root-level form (issue #917 part 3), so a
/// top-level scan would miss them.
pub(crate) fn card_inputs(card: &serde_json::Value) -> Vec<&serde_json::Value> {
    card_tags(card, ElementTag::Input)
}

/// A card's header title, for Done/Streaming/topic assertions.
pub(crate) fn card_header(card: &serde_json::Value) -> &str {
    card["header"]["title"]["content"].as_str().unwrap_or("")
}

/// Whether any element anywhere on the card carries `tag` — elements nest in
/// panels, column sets and action blocks, so a top-level scan is not enough.
pub(crate) fn card_has_tag(card: &serde_json::Value, tag: ElementTag) -> bool {
    !card_tags(card, tag).is_empty()
}

/// The markdown a Rich Text Message (`msg_type: "post"`) carries in its one
/// `md` node, if `content` has that lane's shape — the shared reader for a test
/// inspecting the sent message. A post node is not a card element (its tag is
/// `md`, outside [`ElementTag`]), and the post envelope is the viewer's to
/// write, so the test walker reads it here rather than spelling the envelope.
pub(crate) fn rich_post_markdown(content: &serde_json::Value) -> Option<&str> {
    let node = content.get("zh_cn")?.get("content")?.get(0)?.get(0)?;
    if node.get("tag").and_then(serde_json::Value::as_str) != Some("md") {
        return None;
    }
    node.get("text").and_then(serde_json::Value::as_str)
}

/// The last card the app flushed in place — the finalized card.
pub(crate) async fn final_card(platform: &RecordingPlatform) -> serde_json::Value {
    let calls = platform.calls.lock().await;
    calls
        .iter()
        .rev()
        .find_map(|c| match c {
            PlatformCall::UpdateMessage { card, .. } => Some(card.clone()),
            _ => None,
        })
        .expect("the final card must be updated in place")
}

/// The most recent card the platform saw, whether updated in place or sent as
/// a split's continuation card.
pub(crate) async fn latest_card(platform: &RecordingPlatform) -> serde_json::Value {
    let calls = platform.calls.lock().await;
    calls
        .iter()
        .rev()
        .find_map(|c| match c {
            PlatformCall::UpdateMessage { card, .. } | PlatformCall::ReplyCard { card, .. } => {
                Some(card.clone())
            }
            _ => None,
        })
        .expect("a card must have been sent")
}
