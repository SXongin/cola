//! The per-kind payload readers behind [`read_payload`](super::read_payload):
//! one `read_<kind>` per matrix row (ADR-0131 §9), each deciding that kind's
//! body and refs from the JSON alone. A `post` reads block-aware (#1359): the
//! outer array is the block boundary, an `md` passes through verbatim, a
//! `code_block` becomes a dynamic fence, and every marker keeps its paragraph
//! position (ADR-0131 §3, §4.1, §5.1).

use super::{Block, ImageRef, ImageSource, InboundView, MessageKind, Origin, ShareTarget, UNREADABLE};
use crate::feishu::message::FileRef;
use serde_json::{Map, Value};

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
    let mut blocks = post_blocks(payload);
    blocks.extend(file_markers(&files));
    let origin = if blocks.is_empty() {
        Origin::Placeholder
    } else {
        Origin::RichText
    };
    if blocks.is_empty() {
        blocks.push(Block::Marker(UNREADABLE.to_string()));
    }
    view(MessageKind::Post, origin, blocks)
        .with_images(payload_images(payload, MessageKind::Post))
        .with_files(files)
}

/// A `post` body (ADR-0131 §3): the title first as its own line, then one
/// block per outer row of the one representation the payload walks
/// (`content_v2` over `content`). The top-level `files[]` markers are appended
/// by the caller, after every paragraph.
fn post_blocks(payload: &Value) -> Vec<Block> {
    let mut blocks = Vec::new();
    if let Some(title) = payload.get("title").and_then(Value::as_str) {
        let title = title.trim();
        if !title.is_empty() {
            blocks.push(Block::Prose(title.to_string()));
        }
    }
    blocks.extend(content_blocks(payload));
    blocks
}

/// The paragraphs of a card-shaped body, with no title: one block per outer row
/// of the one representation the payload walks (`content_v2` over `content`).
/// Shared by `post` and the inline `interactive` wrapper, which are the same
/// rows (ADR-0131 §3).
fn content_blocks(payload: &Value) -> Vec<Block> {
    let Some(source) = payload.get("content_v2").or_else(|| payload.get("content")) else {
        return Vec::new();
    };
    match source {
        Value::Array(rows) => rows.iter().flat_map(row_blocks).collect(),
        // A single row is still one paragraph, not a dropped payload.
        Value::Object(_) => row_blocks(source),
        _ => Vec::new(),
    }
}

/// One outer row of a `post`: its inline runs concatenate in order, so a
/// `text` run followed by a bold `text` run stays one line (ADR-0131 §3). An
/// `img`/`media`/`emotion` marker keeps its position inside that line; an `hr`
/// or `code_block` is block-level, so it flushes the line and resumes after it.
fn row_blocks(row: &Value) -> Vec<Block> {
    let elements: &[Value] = match row {
        Value::Array(elements) => elements,
        Value::Object(_) => std::slice::from_ref(row),
        _ => return Vec::new(),
    };
    let mut blocks = Vec::new();
    let mut line = String::new();
    for element in elements {
        let Some(element) = element.as_object() else {
            continue;
        };
        match element.get("tag").and_then(Value::as_str).unwrap_or_default() {
            "text" | "md" => push_text(&mut line, element),
            "a" => push_link(&mut line, element),
            "at" => push_text_field(&mut line, element, "user_id"),
            "img" => line.push_str("[图片]"),
            "media" => line.push_str("[视频]"),
            "emotion" => line.push_str("[表情]"),
            "hr" => {
                flush_line(&mut blocks, &mut line);
                blocks.push(Block::Rule);
            }
            "code_block" => {
                flush_line(&mut blocks, &mut line);
                blocks.push(code_block(element));
            }
            _ => {}
        }
    }
    flush_line(&mut blocks, &mut line);
    blocks
}

fn push_text(line: &mut String, element: &Map<String, Value>) {
    push_text_field(line, element, "text");
}

fn push_text_field(line: &mut String, element: &Map<String, Value>, field: &str) {
    if let Some(text) = element.get(field).and_then(Value::as_str) {
        line.push_str(text);
    }
}

/// An `a` element: `[text](href)`, or the text alone when the href is empty
/// (ADR-0131 §3).
fn push_link(line: &mut String, element: &Map<String, Value>) {
    let text = element.get("text").and_then(Value::as_str).unwrap_or_default();
    match element.get("href").and_then(Value::as_str) {
        Some(href) if !href.is_empty() => {
            line.push('[');
            line.push_str(text);
            line.push_str("](");
            line.push_str(href);
            line.push(')');
        }
        _ => line.push_str(text),
    }
}

/// A block-level `code_block` (ADR-0131 §4.1): the renderer sizes the fence
/// past the longest backtick run in the body, with the language on the opener.
fn code_block(element: &Map<String, Value>) -> Block {
    Block::Code {
        lang: element
            .get("language")
            .and_then(Value::as_str)
            .filter(|lang| !lang.is_empty())
            .map(str::to_string),
        body: element
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    }
}

/// A row is one line: a blank run contributes no block.
fn flush_line(blocks: &mut Vec<Block>, line: &mut String) {
    if !line.trim().is_empty() {
        blocks.push(Block::Prose(std::mem::take(line)));
    } else {
        line.clear();
    }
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

/// A voice, video or sticker marker: its label is its whole body and nothing in
/// it is downloadable (ADR-0131 §3).
pub(super) fn read_media(kind: MessageKind) -> InboundView {
    marker_view(kind, Origin::Media)
}

/// A chat/user card share (#1366): the marker is the whole body, and the
/// payload's `chat_id` / `user_id` is kept as the target a bounded lookup names.
/// A payload without an id, or with a blank one, keeps the bare `[分享]` and
/// asks for no read.
pub(super) fn read_share(kind: MessageKind, payload: Option<&Value>) -> InboundView {
    let ids = |key: &str| {
        payload
            .and_then(|payload| payload.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
    };
    let mut view = marker_view(kind, Origin::Media);
    view.share = match kind {
        MessageKind::ShareChat => ids("chat_id").map(ShareTarget::Chat),
        MessageKind::ShareUser => ids("user_id").map(ShareTarget::User),
        _ => None,
    };
    view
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
    let readable = text.is_some() || !files.is_empty();
    // An inline wrapper with no readable text and no file carries nothing the
    // prompt can use, so its *shape* still waits for the rendered view; the
    // body stays the same `[其他消息]` marker. A readable inline wrapper is the
    // user's typed text, read block-aware like a `post` body but with no title
    // line (ADR-0131 §3, §5.1).
    let (origin, blocks) = if card || !inline || !readable {
        (Origin::CardView, vec![Block::Marker(UNREADABLE.to_string())])
    } else {
        let mut blocks = content_blocks(payload);
        if blocks.is_empty()
            && let Some(text) = text.filter(|text| !text.is_empty())
        {
            // A shape the row walker does not know still keeps its text; a
            // text-less wrapper never contributes an empty prose block before
            // its `files[]` markers.
            blocks.push(Block::Prose(text));
        }
        blocks.extend(file_markers(&files));
        (Origin::InlineCard, blocks)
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
        share: None,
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

/// One `[文件: name]` marker per file — ADR-0131 §3's line per `files[]` entry,
/// appended after a rich-text or inline body, and after a hydrated card view's
/// prose.
pub(super) fn file_markers(files: &[FileRef]) -> Vec<Block> {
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
        // Only the legacy 1.0 fallback copy's `img` is the upgrade
        // illustration, not the card the user sees; an inline wrapper is the
        // user's typed text, so its images are always real (ADR-0131 §5.2,
        // #1355).
        MessageKind::Interactive if !is_legacy_fallback(payload) => img_keys(payload),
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

/// Feishu's legacy 1.0 fallback copy shows one fixed sentence beside an
/// "upgrade your client" illustration (§5.2, #1355). It has shipped with and
/// without the comma; a card's own prose that merely starts with it is not
/// this sentence.
const LEGACY_FALLBACK_SENTENCES: [&str; 2] = [
    "请升级至最新版本客户端，以查看内容",
    "请升级至最新版本客户端以查看内容",
];

/// Whether the payload is Feishu's legacy 1.0 fallback copy: it has the
/// `elements` shape and its **only** non-empty element-level text is exactly
/// one of [`LEGACY_FALLBACK_SENTENCES`] (after trimming). A real 1.0 card that
/// also carries its own prose — in another element or as a continuation of the
/// sentence — is not the fallback and keeps its image. The filter never reads a
/// `title`; an inline `content`/`content_v2` wrapper is not this shape. Pure,
/// and it filters refs the message already carried rather than adding a read
/// (§5.2, #1355).
fn is_legacy_fallback(payload: &Value) -> bool {
    let Some(elements) = payload.get("elements") else {
        return false;
    };
    let mut texts = Vec::new();
    element_texts(elements, &mut texts);
    texts.len() == 1
        && LEGACY_FALLBACK_SENTENCES
            .iter()
            .any(|sentence| texts[0].trim() == *sentence)
}

/// Collect every non-empty element-level `text` value under `elements`, never a
/// `title` string.
fn element_texts<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
    match value {
        Value::Array(items) => {
            for item in items {
                element_texts(item, out);
            }
        }
        Value::Object(map) => {
            if let Some(text) = map.get("text").and_then(Value::as_str)
                && !text.trim().is_empty()
            {
                out.push(text);
            }
            for (key, child) in map {
                if key != "title" {
                    element_texts(child, out);
                }
            }
        }
        _ => {}
    }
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
