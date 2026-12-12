//! What a Feishu message means to cola: its readable text, the images and
//! files it carries, and its @mentions. Pure content helpers plus the
//! quoted-context fetch that composes them; the WS transport lives in the
//! sibling `ws` module.

use crate::feishu::Platform;
use crate::feishu::client::{FileAttachment, ImageAttachment};
use crate::feishu::event::{Mention, MessageData};
use std::sync::Arc;

/// The readable text of a message payload — shared by the live receive path and
/// the quoted-context fetch so "what is this message's text" is defined once.
/// Text messages carry `{"text": "..."}`; cards/interactive/post messages may
/// embed user text (extracted once, never duplicated); anything else degrades
/// to a per-type placeholder instead of leaking raw content JSON.
pub(crate) fn message_text(message_type: &str, content: &str) -> String {
    if message_type == "text"
        && let Ok(content) = serde_json::from_str::<serde_json::Value>(content)
    {
        return content["text"].as_str().unwrap_or("").to_string();
    }
    // Non-text messages can still be cards with user text inside (the client
    // sometimes wraps input in a card: {"title":"","content":[[{"tag":"text",
    // "text":"..."}]]}). Without extracting it, the raw JSON leaks into the
    // prompt and shows up verbatim on the OpenChamber side.
    if let Some(text) = extract_card_text(content) {
        return text;
    }
    // A message with no text of its own reads as its files — `[文件: <name>]`,
    // one per file (a `file` message, or a rich-text message that attached a
    // file with no caption). The model (and the user's own transcript record)
    // then sees WHICH file, never the opaque `{"file_key":…}` JSON; an unnamed
    // file falls back to the neutral default. A payload with no downloadable
    // ref keeps the per-type placeholder.
    let files = extract_file_refs(content, message_type);
    if !files.is_empty() {
        return files
            .iter()
            .map(|file| format!("[文件: {}]", file.name))
            .collect::<Vec<_>>()
            .join("\n");
    }
    // No readable text — never leak raw content JSON (`{"image_key":...}`) into
    // the prompt. A per-type placeholder tells the model what kind of message
    // it was instead of wasting tokens on opaque JSON.
    message_placeholder(message_type)
}

pub(crate) fn parse_message_content(msg: &MessageData) -> String {
    message_text(&msg.message_type, &msg.content)
}

/// A human-readable placeholder for a message with no extractable text,
/// replacing what would otherwise leak raw content JSON into the prompt.
fn message_placeholder(message_type: &str) -> String {
    let label = match message_type {
        "image" => "图片",
        "video" | "media" => "视频",
        "audio" => "语音",
        "file" => "文件",
        "sticker" => "表情",
        "share_chat" | "share_user" => "分享",
        "merge_forward" => "合并转发",
        _ => "其他消息",
    };
    format!("[{label}]")
}

/// The prose Feishu's legacy 1.0 fallback copy shows in place of a Card JSON
/// 2.0 body, alongside an "upgrade your client" illustration (#1355).
const UPGRADE_PLACEHOLDER_TEXT: &str = "请升级至最新版本客户端";

/// Whether a raw payload carries the legacy upgrade-placeholder prose. A
/// forwarded Card JSON 2.0 message's raw content is that fallback copy — a
/// title, the placeholder `img` and 「请升级至最新版本客户端，以查看内容」 — whose
/// image is decoration, never part of the card the user sees (ADR-0131 §5.2).
/// Only `interactive` payloads ever carry that copy, so the caller scopes the
/// guard there: ordinary prose may quote the notice and keep its own images.
/// Pure: the guard filters refs the message already carried and adds no read.
fn carries_upgrade_placeholder(v: &serde_json::Value) -> bool {
    fn any_string_contains(v: &serde_json::Value, needle: &str) -> bool {
        match v {
            serde_json::Value::String(s) => s.contains(needle),
            serde_json::Value::Array(arr) => arr.iter().any(|val| any_string_contains(val, needle)),
            serde_json::Value::Object(map) => map.values().any(|val| any_string_contains(val, needle)),
            _ => false,
        }
    }
    any_string_contains(v, UPGRADE_PLACEHOLDER_TEXT)
}

/// The image keys embedded in a message's content: for `image` messages the
/// content is `{"image_key":"..."}`; for rich-text `post` messages elements
/// carry `tag: "img"` with an `image_key`. Empty when nothing is downloadable.
///
/// An `interactive` payload carrying the legacy upgrade-placeholder prose
/// contributes no raw key at all: its `img` is the fallback copy's
/// illustration, not the card's image (ADR-0131 §5.2, #1355). A readable 1.0
/// card's own image is untouched, and every other `msg_type` — a `post` whose
/// prose merely quotes the notice, for one — is never filtered.
pub(crate) fn extract_image_keys(content: &str, message_type: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(content) else {
        return Vec::new();
    };
    if message_type == "interactive" && carries_upgrade_placeholder(&v) {
        return Vec::new();
    }
    if message_type == "image" {
        return v
            .get("image_key")
            .and_then(|k| k.as_str())
            .map(|k| vec![k.to_string()])
            .unwrap_or_default();
    }
    // The client's post payload carries the SAME elements in both `content` and
    // `content_v2` — when both are present, walk only one (v2 is canonical),
    // otherwise every embedded image is collected twice and the prompt gets
    // duplicate attachments. Same rule as `extract_card_text`.
    let source = if v.get("content").is_some() && v.get("content_v2").is_some() {
        &v["content_v2"]
    } else {
        &v
    };
    let mut out = Vec::new();
    collect_image_keys(source, &mut out);
    out
}

fn collect_image_keys(v: &serde_json::Value, out: &mut Vec<String>) {
    match v {
        serde_json::Value::Object(map) => {
            if map.get("tag").and_then(|t| t.as_str()) == Some("img")
                && let Some(k) = map.get("image_key").and_then(|k| k.as_str())
            {
                out.push(k.to_string());
            }
            for val in map.values() {
                collect_image_keys(val, out);
            }
        }
        serde_json::Value::Array(arr) => {
            for val in arr {
                collect_image_keys(val, out);
            }
        }
        _ => {}
    }
}

/// One file reference embedded in a message: the `file_key` to download and the
/// display name. A rich-text message's top-level `files[]` carries entries the
/// Feishu client produces when a file is attached to a message with text; a
/// `file` message carries one directly. A folder entry (`is_folder: true`) has
/// no payload — `key` is empty and `folder` set, so the caller reports it as
/// unsupported instead of downloading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileRef {
    pub key: String,
    pub name: String,
    pub folder: bool,
}

/// The display name an inbound attachment reads when the message carried none
/// (`file_name` absent on an older payload). The same neutral default a File
/// Content uses (ADR-0076).
fn default_attachment_name() -> &'static str {
    crate::backend::file_content::DEFAULT_FILE_NAME
}

/// The files embedded in a message: a `file` message's own content
/// (`{"file_key":"…","file_name":"…"}`), and a rich-text message's top-level
/// `files[]` array (the shape the Feishu client produces when a file is
/// attached to a message with text — the `msg_type:"post"` form). Empty when
/// there is nothing downloadable.
pub(crate) fn extract_file_refs(content: &str, message_type: &str) -> Vec<FileRef> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(content) else {
        return Vec::new();
    };
    if message_type == "file" {
        let key = v.get("file_key").and_then(|k| k.as_str());
        return key
            .filter(|k| !k.is_empty())
            .map(|key| {
                vec![FileRef {
                    key: key.to_string(),
                    name: file_name(&v),
                    folder: false,
                }]
            })
            .unwrap_or_default();
    }
    let Some(files) = v.get("files").and_then(|f| f.as_array()) else {
        return Vec::new();
    };
    files
        .iter()
        .filter_map(|entry| {
            let folder = entry.get("is_folder").and_then(|f| f.as_bool()).unwrap_or(false);
            let key = entry
                .get("file_key")
                .and_then(|k| k.as_str())
                .unwrap_or_default()
                .to_string();
            // Nothing to download and not a folder: no reference at all (never
            // a guessed one).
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
fn file_name(entry: &serde_json::Value) -> String {
    entry
        .get("file_name")
        .and_then(|n| n.as_str())
        .filter(|n| !n.is_empty())
        .unwrap_or(default_attachment_name())
        .to_string()
}

/// A message's prompt-relevant source, before any download: the quoted text and
/// the attachment references. The split lets the caller inject the text on its
/// own budget and download the attachments best-effort afterwards (ADR-0076's
/// inbound amendment) — a slow download then delays the attachments alone, not
/// the quoted text.
pub(crate) struct QuotedSource {
    pub text: String,
    pub image_keys: Vec<String>,
    pub file_refs: Vec<FileRef>,
}

/// The most a non-forward quote's text may occupy. A merged forward is not
/// re-capped here: the renderer's own 4000-character tree cap is the budget for
/// its transcript (#1350).
const QUOTED_TEXT_CAP: usize = 2000;

/// The deadline a quote's own reads must finish inside. The caller races the
/// whole `quoted_source` at 1.5s, so a card's second (view) read — or a
/// merged-forward render — gets only what the first read left of this: the
/// placeholder is decided here, never by the outer race, which would drop the
/// quote entirely.
const QUOTED_SOURCE_BUDGET: std::time::Duration = std::time::Duration::from_millis(1400);

/// The most a rendered-view read may spend. The quote (#1302) and the receive
/// path (#1353) both cap it here, so a slow Feishu answer degrades to the
/// placeholder instead of holding a caller's window.
pub(crate) const CARD_VIEW_BUDGET: std::time::Duration = std::time::Duration::from_millis(500);

/// Whether a message needs the rendered-view follow-up read: only an
/// `interactive` message whose raw content is the unreadable CardKit wrapper
/// (its `json_card` string is no text the extractor can walk) degrades to the
/// placeholder. Text, image and file messages are structurally excluded, so
/// they never pay a `card_view` read (#1353).
pub(crate) fn needs_rendered_view(message_type: &str, text: &str) -> bool {
    message_type == "interactive" && text == message_placeholder("interactive")
}

/// Read a message's rendered view (`user_card_content`) within `slice`, mapping
/// every failure to `None` so the caller keeps its placeholder. One reader for
/// the quote (#1302) and the receive path (#1353), so the budget and the
/// degrade cannot drift apart; the failure lines are DEBUG — the raw card JSON
/// never reaches a prompt.
pub(crate) async fn rendered_card_view(
    feishu: &Arc<dyn Platform>,
    message_id: &str,
    slice: std::time::Duration,
) -> Option<crate::feishu::card::quote::QuotedView> {
    match tokio::time::timeout(slice, feishu.get_card_view(message_id)).await {
        Ok(Ok(view)) => Some(crate::feishu::card::quote::quoted_view(&view)),
        Ok(Err(e)) => {
            tracing::debug!("card {} view fetch failed: {}", message_id, e);
            None
        }
        Err(_) => {
            tracing::debug!("card {} view read timed out", message_id);
            None
        }
    }
}

/// Fetch + parse a message for quote injection (Quoted Context): fetch it by
/// id and extract its text (mention placeholders → names) plus the refs of the
/// images and files it carries — no download. The returned text is prepended to
/// the reply's prompt so the model sees what the reply answers, including when
/// the parent is missing from session history (lobby-session switch,
/// compaction).
///
/// The bot's own @mention in the quoted text is not stripped (resolving the bot
/// id would add an API call per quote); a quoted bot mention keeps its display
/// name, which is fine for context.
pub(crate) async fn quoted_source(
    feishu: &Arc<dyn Platform>,
    message_id: &str,
) -> crate::error::Result<QuotedSource> {
    let started = tokio::time::Instant::now();
    let msg = feishu.get_message(message_id).await?;
    let mut raw = message_text(&msg.msg_type, &msg.content);
    let mut image_keys = extract_image_keys(&msg.content, &msg.msg_type);
    // A **Merged Forward**'s readable content is its sub-message tree, which
    // `get_message` already returned; the same renderer the receive path uses
    // turns it into a transcript (#1350). On failure (or an empty tree) the
    // `[合并转发]` placeholder stands.
    if msg.msg_type == "merge_forward" {
        let deadline = started + QUOTED_SOURCE_BUDGET;
        if let Some(transcript) = crate::feishu::forward::render_forward(
            feishu,
            message_id,
            &msg.items,
            deadline,
            crate::feishu::forward::local_stamp,
        )
        .await
        {
            raw = transcript;
        }
    }
    // A Card JSON 2.0 message's `raw_card_content` is the CardKit-internal
    // wrapper (`{"json_card": …}`), which the extractor cannot read — quoting a
    // cola card degraded to `[其他消息]` (#1302). The rendered view
    // (`user_card_content`) is the card as the user saw it, so one follow-up
    // read is what recovers its prose and its image keys. Cards only: Feishu
    // documents the parameter as inert for every other `msg_type`
    // (获取消息内容), and the quote fetch already shares its 1.5s budget.
    if needs_rendered_view(&msg.msg_type, &raw) {
        // What is left of the quote's own deadline, capped: the view read can
        // never push `quoted_source` past the caller's 1.5s race, so a slow
        // second read keeps today's `[其他消息]` instead of dropping the quote.
        let slice = QUOTED_SOURCE_BUDGET
            .saturating_sub(started.elapsed())
            .min(CARD_VIEW_BUDGET);
        if let Some(quoted) = rendered_card_view(feishu, message_id, slice).await {
            match quoted.text {
                Some(text) => raw = text,
                None => tracing::debug!("quoted card {} has no readable prose", message_id),
            }
            // The rendered view is the only place a 2.0 card's image keys
            // live; a card's raw form carries `image_key`, never `img_key`, so
            // the two lists cannot collide.
            image_keys.extend(quoted.image_keys);
        }
    }
    let text = strip_mentions(&raw, &msg.mentions, "");
    // The 2000-character quote cap lives here, not in the caller: the renderer
    // already capped a merged forward's tree at 4000 (#1350).
    let text = if msg.msg_type == "merge_forward" {
        text
    } else {
        text.chars().take(QUOTED_TEXT_CAP).collect()
    };
    Ok(QuotedSource {
        text,
        image_keys,
        file_refs: extract_file_refs(&msg.content, &msg.msg_type),
    })
}

/// A message's downloaded attachments: the payloads plus the refs that could
/// not be turned into one (a folder entry, a failed download) — reported, never
/// dropped silently (ADR-0076's inbound amendment).
pub(crate) struct DownloadedAttachments {
    pub images: Vec<ImageAttachment>,
    pub files: Vec<FileAttachment>,
    pub omitted: Vec<crate::bridge::OmittedAttachment>,
}

/// Download a message's images and files, recording every ref the download did
/// not resolve. The one downloader both the receive path (the message's own
/// attachments) and Quoted Context (the parent's) run, so the two cannot drift.
/// Best-effort: a failure loses only that attachment, and each call keeps its
/// own platform timeout (10s image / 30s file). Runs on the caller's task, so
/// the WS read loop keeps reading while a download is in flight.
pub(crate) async fn download_attachments(
    feishu: &Arc<dyn Platform>,
    message_id: &str,
    image_keys: &[String],
    file_refs: &[FileRef],
) -> DownloadedAttachments {
    let mut images = Vec::new();
    let mut files = Vec::new();
    let mut omitted = Vec::new();
    for key in image_keys {
        match feishu.download_image(message_id, key).await {
            Ok(img) => images.push(img),
            Err(e) => {
                tracing::warn!("download image {} failed: {}", key, e);
                omitted.push(crate::bridge::OmittedAttachment {
                    name: None,
                    reason: crate::bridge::OmitReason::DownloadFailed,
                });
            }
        }
    }
    for file in file_refs {
        // A folder entry has no payload: report it as unsupported rather than
        // attempt a download.
        if file.folder || file.key.is_empty() {
            omitted.push(crate::bridge::OmittedAttachment {
                name: Some(file.name.clone()),
                reason: crate::bridge::OmitReason::Unsupported,
            });
            continue;
        }
        match feishu.download_file(message_id, &file.key, &file.name).await {
            Ok(downloaded) => files.push(downloaded),
            Err(e) => {
                tracing::warn!("download file {} failed: {}", file.name, e);
                omitted.push(crate::bridge::OmittedAttachment {
                    name: Some(file.name.clone()),
                    reason: crate::bridge::OmitReason::DownloadFailed,
                });
            }
        }
    }
    DownloadedAttachments {
        images,
        files,
        omitted,
    }
}

/// Extract the user-visible text from a card/interactive message JSON. The
/// client's card payload carries the SAME text in both `content` and `content_v2`
/// — walk only one of them (v2 is canonical), otherwise the text is collected
/// twice and the prompt gets a duplicated message. Returns None when there is
/// no readable text (e.g. an image message), so the caller falls back to raw.
fn extract_card_text(content: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(content).ok()?;
    let source = if v.get("content_v2").is_some() {
        v.get("content_v2")
    } else {
        v.get("content")
    }?;
    let mut out = String::new();
    collect_text_fields(source, &mut out);
    let text = out.trim();
    if text.is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

fn collect_text_fields(v: &serde_json::Value, out: &mut String) {
    match v {
        serde_json::Value::Object(map) => {
            if let Some(serde_json::Value::String(s)) = map.get("text") {
                out.push_str(s);
            }
            for val in map.values() {
                collect_text_fields(val, out);
            }
        }
        serde_json::Value::Array(arr) => {
            for val in arr {
                collect_text_fields(val, out);
            }
        }
        _ => {}
    }
}

/// True when any mention targets the bot itself (`bot_open_id`). Used to know
/// whether a group message addressed cola directly.
pub(crate) fn is_mentioned(mentions: &[Mention], bot_open_id: &str) -> bool {
    mentions
        .iter()
        .any(|m| m.id.as_ref().and_then(|i| i.open_id.as_deref()) == Some(bot_open_id))
}

/// Replace @mention placeholders (`@_user_1`) in text with readable names:
/// the bot's own mention is dropped, other mentions become `@名字`, so the
/// AI sees who was referenced instead of opaque `@_user_N` tokens.
pub(crate) fn strip_mentions(text: &str, mentions: &[Mention], bot_open_id: &str) -> String {
    if mentions.is_empty() {
        return text.to_string();
    }
    let mut out = text.to_string();
    for m in mentions {
        let Some(key) = m.key.as_deref() else { continue };
        if !out.contains(key) {
            continue;
        }
        let is_bot = m.id.as_ref().and_then(|i| i.open_id.as_deref()) == Some(bot_open_id);
        let replacement = if is_bot {
            ""
        } else if let Some(name) = m.name.as_deref() {
            &format!("@{name}")
        } else {
            ""
        };
        out = out.replace(key, replacement);
    }
    out.trim().to_string()
}

/// Remove Feishu @mention placeholder tokens (`@_user_N`) from arbitrary text,
/// regardless of any mentions mapping. Used to clean stale session names that
/// were persisted before mention stripping existed (they would otherwise leak
/// `@_user_1` into a card header or the `/switch` card).
pub(crate) fn strip_mention_tokens(text: &str) -> String {
    text.split_whitespace()
        .filter(|w| !w.starts_with("@_user_"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_text_message() {
        let msg = MessageData {
            message_id: "msg_1".into(),
            root_id: None,
            parent_id: None,
            thread_id: None,
            chat_id: "chat_1".into(),
            chat_type: "p2p".into(),
            message_type: "text".into(),
            content: r#"{"text": "hello world"}"#.into(),
            mentions: vec![],
        };
        assert_eq!(parse_message_content(&msg), "hello world");
    }

    #[test]
    fn parse_non_text_message() {
        let msg = MessageData {
            message_id: "msg_2".into(),
            root_id: Some("root_1".into()),
            parent_id: None,
            thread_id: None,
            chat_id: "chat_1".into(),
            chat_type: "group".into(),
            message_type: "image".into(),
            content: r#"{"image_key": "abc123"}"#.into(),
            mentions: vec![],
        };
        // Raw content JSON must never leak into the prompt — a placeholder.
        assert_eq!(parse_message_content(&msg), "[图片]");
    }

    #[test]
    fn placeholders_cover_each_media_type() {
        let cases = [
            ("image", "[图片]"),
            ("video", "[视频]"),
            ("media", "[视频]"),
            ("audio", "[语音]"),
            ("file", "[文件]"),
            ("sticker", "[表情]"),
            ("share_chat", "[分享]"),
            // Feishu spells it `merge_forward` (no `d`); the old test pinned a
            // type the platform never sends, so the placeholder never fired.
            ("merge_forward", "[合并转发]"),
            ("unknown_type", "[其他消息]"),
        ];
        for (msg_type, expected) in cases {
            let msg = MessageData {
                message_id: "msg_m".into(),
                root_id: None,
                parent_id: None,
                thread_id: None,
                chat_id: "chat_1".into(),
                chat_type: "p2p".into(),
                message_type: msg_type.into(),
                content: r#"{"some_key":"xyz"}"#.into(),
                mentions: vec![],
            };
            assert_eq!(parse_message_content(&msg), expected, "for type {msg_type}");
        }
    }

    #[test]
    fn image_keys_extracted_for_image_and_post_messages() {
        // Standalone image message.
        let keys = extract_image_keys(r#"{"image_key":"img_a"}"#, "image");
        assert_eq!(keys, vec!["img_a"]);

        // Post (rich text) with text + image elements — the "screenshot +
        // caption" composer shape.
        let post = r#"{"title":"","content":[[{"tag":"text","text":"看看这个报错"}],[{"tag":"img","image_key":"img_b"}]]}"#;
        assert_eq!(extract_image_keys(post, "post"), vec!["img_b"]);

        // Text messages carry no image keys.
        assert!(extract_image_keys(r#"{"text":"hi"}"#, "text").is_empty());

        // Unparseable content degrades to empty.
        assert!(extract_image_keys("not json", "image").is_empty());
    }

    #[test]
    fn image_keys_post_not_duplicated_across_content_and_content_v2() {
        // Real post payload: the same elements appear in both `content` and
        // `content_v2`. Walking both downloads and attaches the image twice
        // (observed live: one screenshot became two identical file parts).
        let post = r#"{"title":"","content":[[{"tag":"img","image_key":"img_dup"}]],"content_v2":[[{"tag":"img","image_key":"img_dup"}]]}"#;
        assert_eq!(extract_image_keys(post, "post"), vec!["img_dup"]);

        // Text + two distinct images, duplicated across both fields, keeps one
        // key per actual image.
        let post = r#"{"title":"","content":[[{"tag":"text","text":"看图"}],[{"tag":"img","image_key":"img_a"},{"tag":"img","image_key":"img_b"}]],"content_v2":[[{"tag":"text","text":"看图"}],[{"tag":"img","image_key":"img_a"},{"tag":"img","image_key":"img_b"}]]}"#;
        assert_eq!(extract_image_keys(post, "post"), vec!["img_a", "img_b"]);
    }

    /// A forwarded Card JSON 2.0 message's raw content is Feishu's legacy 1.0
    /// fallback copy: title, the upgrade-placeholder `img` and 「请升级至最新
    /// 版本客户端，以查看内容」. That illustration is decoration, never a ref —
    /// a payload carrying the fallback prose contributes no raw image key —
    /// while a readable 1.0 card's own image still does (#1355, ADR-0131 §5.2).
    #[test]
    fn a_legacy_upgrade_placeholder_image_is_not_a_ref() {
        let fallback = r#"{"title":"✅ 完成","elements":[[{"tag":"img","image_key":"img_placeholder"},{"tag":"text","text":"请升级至最新版本客户端，以查看内容"},{"tag":"text","text":""}]]}"#;
        assert!(extract_image_keys(fallback, "interactive").is_empty());

        let readable = r#"{"title":"截图","elements":[[{"tag":"img","image_key":"img_real"}]]}"#;
        assert_eq!(extract_image_keys(readable, "interactive"), vec!["img_real"]);
    }

    /// The filter is scoped to the `interactive` legacy copy: a rich-text
    /// `post` may quote the upgrade notice as ordinary prose and still carry a
    /// real screenshot, which must attach (#1355).
    #[test]
    fn a_post_quoting_the_upgrade_notice_keeps_its_image() {
        let post = r#"{"content":[[{"tag":"text","text":"请升级至最新版本客户端"},{"tag":"img","image_key":"img_v2"}]]}"#;
        assert_eq!(extract_image_keys(post, "post"), vec!["img_v2"]);
    }

    #[test]
    fn image_keys_ignores_non_img_image_key_fields() {
        // A generic `image_key` field NOT under a `tag:"img"` element must not
        // be treated as a downloadable image.
        let v = r#"{"extra":{"image_key":"not_an_element"}}"#;
        assert!(extract_image_keys(v, "post").is_empty());
    }

    /// A `file` message's content yields one ref; the body names it, never the
    /// opaque content JSON. A payload with no downloadable ref keeps `[文件]`.
    #[test]
    fn file_message_names_its_file() {
        let refs = extract_file_refs(r#"{"file_key":"fk_1","file_name":"P3173R0.pdf"}"#, "file");
        assert_eq!(
            refs,
            vec![FileRef {
                key: "fk_1".into(),
                name: "P3173R0.pdf".into(),
                folder: false,
            }]
        );
        assert_eq!(
            parse_message_content(&MessageData {
                message_id: "m".into(),
                root_id: None,
                parent_id: None,
                thread_id: None,
                chat_id: "c".into(),
                chat_type: "p2p".into(),
                message_type: "file".into(),
                content: r#"{"file_key":"fk_1","file_name":"P3173R0.pdf"}"#.into(),
                mentions: vec![],
            }),
            "[文件: P3173R0.pdf]"
        );
        // No name: the neutral default; no ref at all: the bare placeholder.
        assert_eq!(
            extract_file_refs(r#"{"file_key":"fk_2"}"#, "file")[0].name,
            "file"
        );
        assert!(extract_file_refs(r#"{"some_key":"xyz"}"#, "file").is_empty());
    }

    /// A rich-text message with NO text of its own but a file attached reads as
    /// its file (`[文件: <name>]`), not the opaque per-type placeholder; with
    /// text, the caption stands (the success marker is only for a text-less
    /// message — ADR-0076's inbound amendment).
    #[test]
    fn a_text_less_post_attachment_names_the_file() {
        let msg = |content: &str| MessageData {
            message_id: "m".into(),
            root_id: None,
            parent_id: None,
            thread_id: None,
            chat_id: "c".into(),
            chat_type: "p2p".into(),
            message_type: "post".into(),
            content: content.into(),
            mentions: vec![],
        };
        // An attached file with nothing else (here beside an image element).
        let bare = r#"{"content":[[{"tag":"img","image_key":"img_x"}]],"files":[{"file_key":"fk_1","file_name":"P3173R0.pdf","is_folder":false}]}"#;
        assert_eq!(parse_message_content(&msg(bare)), "[文件: P3173R0.pdf]");
        // With a caption, the caption is the body; no marker is added.
        let captioned = r#"{"content":[[{"tag":"text","text":"我发这个文件吧"}]],"files":[{"file_key":"fk_1","file_name":"P3173R0.pdf","is_folder":false}]}"#;
        assert_eq!(parse_message_content(&msg(captioned)), "我发这个文件吧");
    }

    /// A rich-text message's top-level `files[]` (the shape the Feishu client
    /// actually produces for a file attached to a message with text) yields
    /// every file, and a folder entry is surfaced (not dropped) so the caller
    /// can report it as unsupported.
    #[test]
    fn post_level_files_array_yields_every_file_and_marks_folders() {
        let post = r#"{"content":[[{"tag":"text","text":"我发这个文件吧"}]],"files":[{"file_key":"file_v3_1","file_name":"P3173R0.pdf","is_folder":false},{"file_key":"","file_name":"docs","is_folder":true}]}"#;
        assert_eq!(
            extract_file_refs(post, "post"),
            vec![
                FileRef {
                    key: "file_v3_1".into(),
                    name: "P3173R0.pdf".into(),
                    folder: false,
                },
                FileRef {
                    key: String::new(),
                    name: "docs".into(),
                    folder: true,
                },
            ]
        );
        // No files array: nothing.
        assert!(extract_file_refs(r#"{"text":"hi"}"#, "text").is_empty());
        assert!(extract_file_refs("not json", "post").is_empty());
    }

    /// Feishu sometimes delivers the user's input as a CARD (msg_type
    /// "interactive"/"post") whose content is the message JSON. The visible
    /// text must be extracted — from `content_v2`/`content` only ONCE — not
    /// forwarded as raw JSON (or duplicated) to the AI.
    #[test]
    fn parse_card_message_extracts_user_text() {
        let msg = MessageData {
            message_id: "msg_3".into(),
            root_id: None,
            parent_id: None,
            thread_id: None,
            chat_id: "chat_1".into(),
            chat_type: "p2p".into(),
            message_type: "interactive".into(),
            // `content` and `content_v2` carry the same text.
            content: r#"{"title":"","content":[[{"tag":"text","text":"你说的AI回复镜像是什么意思？"}]],"content_v2":[[{"tag":"text","text":"你说的AI回复镜像是什么意思？"}]]}"#.into(),
            mentions: vec![],
        };
        let text = parse_message_content(&msg);
        assert_eq!(
            text, "你说的AI回复镜像是什么意思？",
            "text must be extracted once: {}",
            text
        );
        assert!(!text.contains("content"), "raw JSON must not leak: {}", text);
    }

    /// The `raw_card_content` form of a Card JSON 2.0 message is a CardKit
    /// wrapper whose body the plain extractor cannot read; that is exactly why
    /// `quoted_source` takes a second, rendered read (#1302).
    #[test]
    fn a_card_kit_wrapper_alone_is_unreadable() {
        let msg = MessageData {
            message_id: "msg_card".into(),
            root_id: None,
            parent_id: None,
            thread_id: None,
            chat_id: "chat_1".into(),
            chat_type: "p2p".into(),
            message_type: "interactive".into(),
            content: r#"{"json_card":"{\"schema\":\"2.0\",\"body\":{\"id\":\"_1\",\"property\":{\"elements\":[]}}}"}"#.into(),
            mentions: vec![],
        };
        assert_eq!(parse_message_content(&msg), "[其他消息]");
    }

    /// The rendered-view read is guarded structurally: only an `interactive`
    /// message that degraded to its placeholder asks for one, so text, image
    /// and file messages never pay the extra request (#1353).
    #[test]
    fn only_an_unreadable_interactive_message_needs_the_rendered_view() {
        assert!(needs_rendered_view("interactive", "[其他消息]"));
        assert!(!needs_rendered_view("interactive", "readable user text"));
        assert!(!needs_rendered_view("text", "hi"));
        assert!(!needs_rendered_view("image", "[图片]"));
        assert!(!needs_rendered_view("file", "[文件: a.pdf]"));
        assert!(!needs_rendered_view("merge_forward", "[合并转发]"));
    }

    fn mention(key: &str, open_id: &str, name: &str) -> crate::feishu::event::Mention {
        crate::feishu::event::Mention {
            key: Some(key.into()),
            id: Some(crate::feishu::event::MentionId {
                open_id: Some(open_id.into()),
            }),
            name: Some(name.into()),
        }
    }

    #[test]
    fn strip_mentions_drops_bot_and_names_others() {
        let text = "@_user_1 你好 @_user_2 请 review";
        let mentions = vec![
            mention("@_user_1", "ou_bot", "cola"),
            mention("@_user_2", "ou_li", "李明"),
        ];
        assert_eq!(strip_mentions(text, &mentions, "ou_bot"), "你好 @李明 请 review");
    }

    #[test]
    fn strip_mention_tokens_cleans_stale_session_names() {
        // Stale names persisted before mention stripping existed.
        assert_eq!(strip_mention_tokens("@_user_1 你好"), "你好");
        assert_eq!(strip_mention_tokens("@_user_1 你能做什么？"), "你能做什么？");
        assert_eq!(strip_mention_tokens("frontend-refactor"), "frontend-refactor");
        assert_eq!(strip_mention_tokens(""), "");
    }

    #[test]
    fn strip_mentions_handles_no_mentions() {
        assert_eq!(strip_mentions("hello", &[], "ou_bot"), "hello");
    }

    #[test]
    fn strip_mentions_handles_bot_only_message() {
        let text = "@_user_1 你能做什么？";
        let mentions = vec![mention("@_user_1", "ou_bot", "cola")];
        assert_eq!(strip_mentions(text, &mentions, "ou_bot"), "你能做什么？");
    }

    #[test]
    fn strip_mentions_handles_mention_without_name() {
        let text = "hi @_user_2";
        let mentions = vec![crate::feishu::event::Mention {
            key: Some("@_user_2".into()),
            id: None,
            name: None,
        }];
        assert_eq!(strip_mentions(text, &mentions, "ou_bot"), "hi");
    }

    #[test]
    fn is_mentioned_detects_bot() {
        let mentions = vec![
            mention("@_user_1", "ou_bot", "cola"),
            mention("@_user_2", "ou_li", "李明"),
        ];
        assert!(is_mentioned(&mentions, "ou_bot"));
        assert!(!is_mentioned(&mentions, "ou_other"));
        assert!(!is_mentioned(&[], "ou_bot"));
    }

    /// The 2000-character quote cap lives in `quoted_source` (#1350), not in
    /// the caller: a long ordinary parent is capped here.
    #[tokio::test]
    async fn a_quoted_parent_is_capped_at_two_thousand_chars() {
        use crate::bridge::test_support::RecordingPlatform;

        let platform = RecordingPlatform::new();
        let long = "很".repeat(2500);
        platform.quoted_messages.lock().unwrap().insert(
            "om_long".into(),
            crate::feishu::client::FeishuMessage {
                msg_type: "text".into(),
                content: serde_json::json!({ "text": long }).to_string(),
                mentions: vec![],
                items: vec![],
            },
        );
        let feishu: Arc<dyn Platform> = Arc::new(platform);

        let source = quoted_source(&feishu, "om_long").await.unwrap();
        assert_eq!(source.text.chars().count(), 2000);
    }

    /// A rendered merged forward is not re-capped at 2000: its renderer's own
    /// 4000-character tree cap is the budget (#1350).
    #[tokio::test]
    async fn a_quoted_forward_keeps_the_renderers_own_cap() {
        use crate::bridge::test_support::RecordingPlatform;

        let platform = RecordingPlatform::new();
        platform.quoted_messages.lock().unwrap().insert(
            "om_fwd".into(),
            crate::feishu::client::FeishuMessage {
                msg_type: "merge_forward".into(),
                content: "{}".into(),
                mentions: vec![],
                items: vec![
                    crate::feishu::client::FetchedItem {
                        message_id: "om_fwd".into(),
                        upper_message_id: None,
                        msg_type: "merge_forward".into(),
                        content: "{}".into(),
                        mentions: vec![],
                        sender_id: Some("ou_root".into()),
                        sender_type: Some("user".into()),
                        create_time: Some(0),
                    },
                    crate::feishu::client::FetchedItem {
                        message_id: "om_c1".into(),
                        upper_message_id: Some("om_fwd".into()),
                        msg_type: "text".into(),
                        content: serde_json::json!({ "text": "很".repeat(2500) }).to_string(),
                        mentions: vec![],
                        sender_id: Some("ou_a".into()),
                        sender_type: Some("user".into()),
                        create_time: Some(0),
                    },
                ],
            },
        );
        let feishu: Arc<dyn Platform> = Arc::new(platform);

        let source = quoted_source(&feishu, "om_fwd").await.unwrap();
        assert!(
            source.text.chars().count() > 2000,
            "the forward keeps its own 4000-character budget: {}",
            source.text.chars().count()
        );
        assert!(source.text.chars().count() <= 4000);
    }
}
