//! The per-kind payload readers behind [`read_payload`](super::read_payload):
//! one `read_<kind>` per matrix row (ADR-0131 §9), each deciding that kind's
//! body and refs from the JSON alone. Today's `post` reader concatenates its
//! text fields with no separator and inserts no marker; #1359 owns the block
//! boundaries, the title and the fence the ADR §3 describes.

use super::{Block, ImageRef, ImageSource, InboundView, MessageKind, Origin, UNREADABLE};
use crate::feishu::message::FileRef;
use serde_json::Value;

pub(super) fn read_text(payload: Option<&Value>) -> InboundView {
    let Some(payload) = payload else {
        return placeholder(MessageKind::Text);
    };
    let text = payload.get("text").and_then(Value::as_str).unwrap_or_default();
    view(
        MessageKind::Text,
        Origin::Typed,
        vec![Block::Prose(text.to_string())],
    )
}

pub(super) fn read_post(payload: Option<&Value>) -> InboundView {
    let Some(payload) = payload else {
        return placeholder(MessageKind::Post);
    };
    let files = payload_files(payload, MessageKind::Post);
    let text = card_text(payload);
    let origin = if text.is_some() || !files.is_empty() {
        Origin::RichText
    } else {
        Origin::Placeholder
    };
    let blocks = text_or_files_or_placeholder(text, &files);
    view(MessageKind::Post, origin, blocks)
        .with_images(payload_images(payload, MessageKind::Post))
        .with_files(files)
}

pub(super) fn read_image(payload: Option<&Value>) -> InboundView {
    let images = payload
        .map(|payload| payload_images(payload, MessageKind::Image))
        .unwrap_or_default();
    marker_view(MessageKind::Image, Origin::Media).with_images(images)
}

pub(super) fn read_file(payload: Option<&Value>) -> InboundView {
    let files = payload
        .map(|payload| payload_files(payload, MessageKind::File))
        .unwrap_or_default();
    let view = if files.is_empty() {
        marker_view(MessageKind::File, Origin::Media)
    } else {
        view(MessageKind::File, Origin::Media, file_markers(&files))
    };
    view.with_files(files)
}

/// A voice, video, sticker or share marker: its label is its whole body and
/// nothing in it is downloadable (ADR-0131 §3).
pub(super) fn read_media(kind: MessageKind) -> InboundView {
    marker_view(kind, Origin::Media)
}

pub(super) fn read_merge_forward() -> InboundView {
    marker_view(MessageKind::MergeForward, Origin::Forward)
}

/// The `interactive` shapes (ADR-0131 §3): the client's inline wrapper, and a
/// CardKit wrapper, a raw 1.0 card, a payload with none of those keys, or an
/// inline wrapper with neither text nor files — the last three wait for the
/// rendered view (ADR-0131 §1: the reader decides whether a view is still
/// needed, so no readable shape stays view-eligible).
pub(super) fn read_interactive(payload: Option<&Value>) -> InboundView {
    let Some(payload) = payload else {
        return marker_view(MessageKind::Interactive, Origin::CardView);
    };
    let files = payload_files(payload, MessageKind::Interactive);
    let card = payload.get("json_card").is_some() || payload.get("elements").is_some();
    let inline = payload.get("content_v2").is_some() || payload.get("content").is_some();
    let text = card_text(payload);
    // An inline wrapper with no readable text and no file carries nothing the
    // prompt can use, so its *shape* still waits for the rendered view; the
    // body stays the same `[其他消息]` marker.
    let (origin, blocks) = if card || !inline || (text.is_none() && files.is_empty()) {
        (Origin::CardView, vec![Block::Marker(UNREADABLE.to_string())])
    } else {
        (Origin::InlineCard, text_or_files_or_placeholder(text, &files))
    };
    view(MessageKind::Interactive, origin, blocks)
        .with_images(payload_images(payload, MessageKind::Interactive))
        .with_files(files)
}

/// A notice is not user content: its view carries no block, so no path can
/// render one (ADR-0131 §3).
pub(super) fn read_system() -> InboundView {
    view(MessageKind::System, Origin::Ignored, Vec::new())
}

pub(super) fn read_unknown() -> InboundView {
    placeholder(MessageKind::Unknown)
}

/// The view a kind contributes when its payload carries nothing readable.
fn placeholder(kind: MessageKind) -> InboundView {
    marker_view(kind, Origin::Placeholder)
}

/// A view whose whole body is the kind's per-type marker.
fn marker_view(kind: MessageKind, origin: Origin) -> InboundView {
    view(kind, origin, vec![marker_block(kind)])
}

fn marker_block(kind: MessageKind) -> Block {
    let marker = marker(kind).expect("a marker kind keeps its marker");
    Block::Marker(marker.to_string())
}

fn view(kind: MessageKind, origin: Origin, blocks: Vec<Block>) -> InboundView {
    InboundView {
        kind,
        origin,
        blocks,
        images: Vec::new(),
        files: Vec::new(),
    }
}

/// ADR-0131 §6's markers: the whole body of a media kind, and the degradation a
/// message with nothing readable contributes. `None` for the kinds whose body
/// is their own text, and for a notice no prompt sees.
fn marker(kind: MessageKind) -> Option<&'static str> {
    Some(match kind {
        MessageKind::Image => "[图片]",
        MessageKind::Media | MessageKind::Video => "[视频]",
        MessageKind::Audio => "[语音]",
        MessageKind::File => "[文件]",
        MessageKind::Sticker => "[表情]",
        MessageKind::ShareChat | MessageKind::ShareUser => "[分享]",
        MessageKind::MergeForward => "[合并转发]",
        MessageKind::Text | MessageKind::Post | MessageKind::Interactive | MessageKind::Unknown => UNREADABLE,
        MessageKind::System => return None,
    })
}

/// The user-visible text of a card-shaped payload: `content_v2` when present,
/// else `content` — never both, because the client duplicates the same elements
/// in each and walking both counts every text and image twice.
fn card_text(payload: &Value) -> Option<String> {
    let source = payload.get("content_v2").or_else(|| payload.get("content"))?;
    let mut out = String::new();
    collect_text(source, &mut out);
    let text = out.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn collect_text(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(text)) = map.get("text") {
                out.push_str(text);
            }
            for value in map.values() {
                collect_text(value, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_text(item, out);
            }
        }
        _ => {}
    }
}

/// A card-shaped payload's body when no rendered view is due: its own text,
/// else one marker per file, else the placeholder.
fn text_or_files_or_placeholder(text: Option<String>, files: &[FileRef]) -> Vec<Block> {
    match text {
        Some(text) => vec![Block::Prose(text)],
        None if !files.is_empty() => file_markers(files),
        None => vec![Block::Marker(UNREADABLE.to_string())],
    }
}

/// One `[文件: name]` marker per file — ADR-0131 §3's line per `files[]` entry,
/// and today's whole body for a text-less rich-text message.
fn file_markers(files: &[FileRef]) -> Vec<Block> {
    files
        .iter()
        .map(|file| Block::Marker(format!("[文件: {}]", file.name)))
        .collect()
}

/// The image keys the payload itself carries (§5.2): an `image` message's own
/// key and the `img` elements of a `post` or inline payload. A rendered view's
/// `img_key`s are folded in later by
/// [`InboundView::apply_card_view`](super::InboundView::apply_card_view).
fn payload_images(payload: &Value, kind: MessageKind) -> Vec<ImageRef> {
    let keys = match kind {
        MessageKind::Image => payload
            .get("image_key")
            .and_then(Value::as_str)
            .map(|key| vec![key.to_string()])
            .unwrap_or_default(),
        MessageKind::Post => img_keys(payload),
        // The legacy fallback copy's `img` is the upgrade illustration, not the
        // card the user sees, so it never becomes a ref (ADR-0131 §5.2, #1355).
        MessageKind::Interactive if !carries_upgrade_placeholder(payload) => img_keys(payload),
        _ => Vec::new(),
    };
    keys.into_iter()
        .map(|key| ImageRef {
            key,
            source: ImageSource::Payload,
        })
        .collect()
}

/// The `img` keys of the one representation the payload walks (`content_v2`
/// over `content`), so an image duplicated across both is collected once.
fn img_keys(root: &Value) -> Vec<String> {
    let source = match (root.get("content"), root.get("content_v2")) {
        (Some(_), Some(v2)) => v2,
        _ => root,
    };
    let mut out = Vec::new();
    collect_img_keys(source, &mut out);
    out
}

fn collect_img_keys(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if map.get("tag").and_then(Value::as_str) == Some("img")
                && let Some(key) = map.get("image_key").and_then(Value::as_str)
            {
                out.push(key.to_string());
            }
            for value in map.values() {
                collect_img_keys(value, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_img_keys(item, out);
            }
        }
        _ => {}
    }
}

/// The prose Feishu's legacy 1.0 fallback copy shows in place of a Card JSON
/// 2.0 body, alongside an "upgrade your client" illustration (§5.2, #1355).
const UPGRADE_PLACEHOLDER_TEXT: &str = "请升级至最新版本客户端";

/// Whether a raw payload carries the legacy upgrade-placeholder prose: pure,
/// and it filters refs the message already carried rather than adding a read.
fn carries_upgrade_placeholder(value: &Value) -> bool {
    fn any_string_contains(value: &Value, needle: &str) -> bool {
        match value {
            Value::String(text) => text.contains(needle),
            Value::Array(items) => items.iter().any(|item| any_string_contains(item, needle)),
            Value::Object(map) => map.values().any(|item| any_string_contains(item, needle)),
            _ => false,
        }
    }
    any_string_contains(value, UPGRADE_PLACEHOLDER_TEXT)
}

/// The files a payload carries (ADR-0131 §3): a `file` message's own key, and
/// the top-level `files[]` a rich-text or inline payload appends.
fn payload_files(payload: &Value, kind: MessageKind) -> Vec<FileRef> {
    if kind == MessageKind::File {
        let key = payload
            .get("file_key")
            .and_then(Value::as_str)
            .unwrap_or_default();
        return (!key.is_empty())
            .then(|| FileRef {
                key: key.to_string(),
                name: file_name(payload),
                folder: false,
            })
            .into_iter()
            .collect();
    }
    match kind {
        MessageKind::Post | MessageKind::Interactive => top_level_files(payload),
        _ => Vec::new(),
    }
}

/// A rich-text message's top-level `files[]`, the shape the Feishu client
/// produces when a file is attached beside text. A folder entry has no payload
/// (`key` empty, `folder` set) so the downloader reports it as unsupported; an
/// entry with neither a key nor a folder is no ref at all.
fn top_level_files(payload: &Value) -> Vec<FileRef> {
    let Some(files) = payload.get("files").and_then(Value::as_array) else {
        return Vec::new();
    };
    files
        .iter()
        .filter_map(|entry| {
            let folder = entry.get("is_folder").and_then(Value::as_bool).unwrap_or(false);
            let key = entry
                .get("file_key")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if key.is_empty() && !folder {
                return None;
            }
            Some(FileRef {
                key,
                name: file_name(entry),
                folder,
            })
        })
        .collect()
}

/// A file entry's display name, or the neutral default when it carried none.
fn file_name(entry: &Value) -> String {
    entry
        .get("file_name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or(crate::backend::file_content::DEFAULT_FILE_NAME)
        .to_string()
}
