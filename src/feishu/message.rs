//! What a Feishu message means to cola: its Quoted Context, the images and
//! files it carries, and its @mentions. The per-shape reading and the three
//! path renders live in the sibling `inbound` module (ADR-0131); these helpers
//! adapt that view for the quote and the receive path. The WS transport lives
//! in the sibling `ws` module.

use crate::feishu::Platform;
use crate::feishu::client::{FileAttachment, ImageAttachment};
use crate::feishu::event::Mention;
use crate::feishu::inbound;
use std::sync::Arc;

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

/// Fetch + parse a message for quote injection (Quoted Context): fetch it by
/// id, hydrate the one read its origin still needs (a card view or a forward
/// tree), and render the view through the `Quoted` path — no download. The
/// returned text is prepended to the reply's prompt so the model sees what the
/// reply answers, including when the parent is missing from session history
/// (lobby-session switch, compaction).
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
    let mut view = inbound::read_payload(&msg.msg_type, &msg.content);
    // The quote's own reads share one inner budget; the caller races the whole
    // fetch at `QUOTE_TOTAL_BUDGET`, and the fetched `items` spare a forwarded
    // quote a second `get_message`.
    inbound::hydrate(
        feishu,
        &mut view,
        message_id,
        Some(&msg.items),
        started + inbound::QUOTE_INNER_BUDGET,
    )
    .await;
    view.strip_mentions(&msg.mentions, "");
    let rendered = inbound::render(&view, inbound::Path::Quoted);
    Ok(QuotedSource {
        text: rendered.text,
        image_keys: rendered.images,
        file_refs: rendered.files,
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

/// True when any mention targets the bot itself (`bot_open_id`). Used to know
/// whether a group message addressed cola directly.
pub(crate) fn is_mentioned(mentions: &[Mention], bot_open_id: &str) -> bool {
    mentions
        .iter()
        .any(|m| m.id.as_ref().and_then(|i| i.open_id.as_deref()) == Some(bot_open_id))
}

/// Replace @mention placeholders (`@_user_1`) in text with readable names:
/// the bot's own mention is dropped, other mentions become `@名字`, so the
/// AI sees who was referenced instead of opaque `@_user_N` tokens. This is the
/// non-trimming core; a block's leading whitespace is insignificant, but a
/// trailing run can be a CommonMark hard break and must survive.
pub(crate) fn replace_mentions(text: &str, mentions: &[Mention], bot_open_id: &str) -> String {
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
    out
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
    use crate::feishu::event::MessageData;

    /// The pre-hydration body of a payload — the receive path's old adapter,
    /// kept here so the reader's vocabulary is still pinned beside the quote's
    /// own tests. A notice contributes no block (ADR-0131 §3).
    fn message_text(message_type: &str, content: &str) -> String {
        let view = inbound::read_payload(message_type, content);
        if view.origin == inbound::Origin::Ignored {
            return inbound::UNREADABLE.to_string();
        }
        view.body()
    }

    fn parse_message_content(msg: &MessageData) -> String {
        message_text(&msg.message_type, &msg.content)
    }

    fn extract_image_keys(content: &str, message_type: &str) -> Vec<String> {
        inbound::read_payload(message_type, content)
            .images
            .into_iter()
            .map(|image| image.key)
            .collect()
    }

    fn extract_file_refs(content: &str, message_type: &str) -> Vec<FileRef> {
        inbound::read_payload(message_type, content).files
    }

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

    /// A rich-text message's attached file appends its `[文件: <name>]` marker
    /// after every paragraph, caption or not (#1359; ADR-0131 §3, §5.1). The
    /// image keeps its `[图片]` position instead of vanishing.
    #[test]
    fn a_post_attachment_names_the_file_after_its_body() {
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
        assert_eq!(parse_message_content(&msg(bare)), "[图片]\n[文件: P3173R0.pdf]");
        // With a caption, the caption is the body and the file follows it.
        let captioned = r#"{"content":[[{"tag":"text","text":"我发这个文件吧"}]],"files":[{"file_key":"fk_1","file_name":"P3173R0.pdf","is_folder":false}]}"#;
        assert_eq!(
            parse_message_content(&msg(captioned)),
            "我发这个文件吧\n[文件: P3173R0.pdf]"
        );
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
    /// shape with no readable inline body asks for one, so text, image and
    /// file messages never pay the extra request (#1353). The shape decides —
    /// an inline wrapper with no text and no files is view-eligible too.
    #[test]
    fn only_an_unreadable_interactive_message_needs_the_rendered_view() {
        let eligible = |message_type: &str, content: &str| {
            inbound::read_payload(message_type, content).wants_card_view()
        };
        assert!(eligible("interactive", r#"{"json_card":"{\"schema\":\"2.0\"}"}"#));
        assert!(eligible(
            "interactive",
            r#"{"content_v2":[[{"tag":"img","image_key":"img_only"}]]}"#
        ));
        assert!(!eligible(
            "interactive",
            r#"{"content_v2":[[{"tag":"text","text":"readable user text"}]]}"#
        ));
        assert!(!eligible("text", r#"{"text":"hi"}"#));
        assert!(!eligible("image", r#"{"image_key":"img_1"}"#));
        assert!(!eligible("file", r#"{"file_key":"fk_1","file_name":"a.pdf"}"#));
        assert!(!eligible("merge_forward", "{}"));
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
    fn replace_mentions_drops_bot_and_names_others() {
        let text = "@_user_1 你好 @_user_2 请 review";
        let mentions = vec![
            mention("@_user_1", "ou_bot", "cola"),
            mention("@_user_2", "ou_li", "李明"),
        ];
        assert_eq!(
            replace_mentions(text, &mentions, "ou_bot").trim_start(),
            "你好 @李明 请 review"
        );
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
    fn replace_mentions_handles_no_mentions() {
        assert_eq!(replace_mentions("hello", &[], "ou_bot"), "hello");
    }

    #[test]
    fn replace_mentions_handles_bot_only_message() {
        let text = "@_user_1 你能做什么？";
        let mentions = vec![mention("@_user_1", "ou_bot", "cola")];
        assert_eq!(
            replace_mentions(text, &mentions, "ou_bot").trim_start(),
            "你能做什么？"
        );
    }

    #[test]
    fn replace_mentions_handles_mention_without_name() {
        let text = "hi @_user_2";
        let mentions = vec![crate::feishu::event::Mention {
            key: Some("@_user_2".into()),
            id: None,
            name: None,
        }];
        // No trimming: the removed token leaves the surrounding space intact.
        assert_eq!(replace_mentions(text, &mentions, "ou_bot"), "hi ");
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
        let body = source
            .text
            .strip_prefix("[引用消息]:\n")
            .expect("the quote carries its path prefix");
        assert_eq!(body.chars().count(), 2000);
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
                        parent_id: None,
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
                        parent_id: None,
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
        let body = source
            .text
            .strip_prefix("[引用消息]:\n")
            .expect("the quote carries its path prefix");
        assert!(
            body.chars().count() > 2000,
            "the forward keeps its own 4000-character budget: {}",
            body.chars().count()
        );
        assert!(body.chars().count() <= 4000);
    }
}
