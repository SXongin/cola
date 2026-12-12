//! ADR-0131 §C's matrix, executable: one case per cell, named `<kind>_<path>`,
//! asserting the exact body and refs today's paths produce. The `interactive`
//! row carries its three sub-shapes (inline wrapper, rendered view, legacy
//! fallback), and five structural cases pin the shapes a gap ticket flips
//! (#1355, #1357, #1359, #1360) or the reader's own decision (#1365). A
//! behaviour change flips one case; a case is never edited to match new
//! behaviour silently.

use super::*;
use crate::feishu::Platform;
use crate::feishu::card::quote::quoted_view;
use crate::feishu::client::FetchedItem;
use crate::feishu::forward::render_forward;
use serde_json::json;
use std::sync::Arc;

/// The stamp and label every row cell carries: the clock and roster are
/// `forward`'s (ADR-0131 §4.3), so the matrix only applies them.
const STAMP: &str = "01-02 03:04";
const LABEL: &str = "成员 1";

/// ADR-0131 §7's quoted caps, named by #1365.
const QUOTE_TEXT_CAP: usize = 2000;
const FORWARD_TEXT_CAP: usize = 4000;

/// One message's message-level contribution: its body, and the refs the path
/// keeps (ADR-0131 §B).
struct Applied {
    body: String,
    images: Vec<String>,
    files: Vec<String>,
}

#[derive(Clone, Copy)]
enum Path {
    Direct,
    Quoted,
    ForwardRow,
}

/// What one path makes of a view. This is the only place a cell applies policy
/// (prefix, caps, attachment decision) — #1365 swaps this call for
/// `render(view, Path)` without touching a case.
fn apply(view: &InboundView, path: Path) -> Applied {
    // A notice is `Ignored` in the view (ADR-0131 §3), but today's paths still
    // deliver the placeholder `message_text` returns for it; #1365 flips this
    // row to 不读 (ADR-0131 §C).
    let raw = if view.origin == Origin::Ignored {
        UNREADABLE.to_string()
    } else {
        view.body()
    };
    let cap = match path {
        Path::Quoted if view.kind == MessageKind::MergeForward => Some(FORWARD_TEXT_CAP),
        Path::Quoted => Some(QUOTE_TEXT_CAP),
        Path::Direct | Path::ForwardRow => None,
    };
    let body = match cap {
        Some(cap) => raw.chars().take(cap).collect::<String>(),
        None => raw,
    };
    let body = match path {
        // The caller appends the reply's own text after the quote's `\n\n`.
        Path::Quoted => format!("[引用消息]:\n{body}"),
        Path::ForwardRow => row(&body),
        Path::Direct => body,
    };
    let attaches = !matches!(path, Path::ForwardRow);
    Applied {
        body,
        images: if attaches {
            view.images.iter().map(|image| image.key.clone()).collect()
        } else {
            Vec::new()
        },
        files: if attaches {
            view.files.iter().map(|file| file.name.clone()).collect()
        } else {
            Vec::new()
        },
    }
}

/// One forwarded row: `[stamp] label: 首行`, continuation lines indented two
/// spaces. Nesting, truncation and the roster stay `forward`'s.
fn row(body: &str) -> String {
    let mut lines = body.lines();
    let mut out = format!("[{STAMP}] {LABEL}: {}", lines.next().unwrap_or_default());
    for line in lines {
        out.push_str("\n  ");
        out.push_str(line);
    }
    out
}

/// Assert one cell: the path's exact body string and the refs it keeps.
fn expect_cell(view: &InboundView, path: Path, body: &str, images: &[&str], files: &[&str]) {
    let applied = apply(view, path);
    assert_eq!(applied.body, body);
    let keys: Vec<&str> = applied.images.iter().map(String::as_str).collect();
    assert_eq!(keys, images);
    let names: Vec<&str> = applied.files.iter().map(String::as_str).collect();
    assert_eq!(names, files);
}

// --- fixtures -------------------------------------------------------------

fn text() -> InboundView {
    read_payload("text", r#"{"text":"你好 cola"}"#)
}

/// #1359's five-block `post`, plus one `img` element and one `files[]` entry:
/// today the blocks concatenate with no separator, the adjacent fences glue
/// into six backticks, and neither ref marks its position (#1359).
const POST: &str = r#"{"title":"","content_v2":[[{"tag":"md","text":"💻 terminal"},{"tag":"img","image_key":"img_shot"}],[{"tag":"md","text":"```\ncurl -sS example.test\n```"}],[{"tag":"md","text":"```\ncd /repo && cargo test\n```"}],[{"tag":"md","text":"```\necho done\n```"}],[{"tag":"md","text":"🐍 Running code"}]],"files":[{"file_key":"fk_notes","file_name":"notes.txt","is_folder":false}]}"#;
const POST_BODY: &str = "💻 terminal```\ncurl -sS example.test\n``````\ncd /repo && cargo test\n``````\necho done\n```🐍 Running code";
const POST_QUOTED: &str = "[引用消息]:\n💻 terminal```\ncurl -sS example.test\n``````\ncd /repo && cargo test\n``````\necho done\n```🐍 Running code";
const POST_ROW: &str = "[01-02 03:04] 成员 1: 💻 terminal```\n  curl -sS example.test\n  ``````\n  cd /repo && cargo test\n  ``````\n  echo done\n  ```🐍 Running code";

fn post() -> InboundView {
    read_payload("post", POST)
}

fn image() -> InboundView {
    read_payload("image", r#"{"image_key":"img_1"}"#)
}

fn file() -> InboundView {
    read_payload("file", r#"{"file_key":"fk_1","file_name":"spec.pdf"}"#)
}

fn audio() -> InboundView {
    read_payload("audio", r#"{"file_key":"fk_voice","duration":3200}"#)
}

/// A voice/video cover is not the content: neither carries a ref (§3).
fn media() -> InboundView {
    read_payload(
        "media",
        r#"{"file_key":"fk_media","image_key":"img_cover","duration":8000}"#,
    )
}

fn video() -> InboundView {
    read_payload("video", r#"{"file_key":"fk_video","duration":8000}"#)
}

fn sticker() -> InboundView {
    read_payload("sticker", r#"{"file_key":"fk_sticker"}"#)
}

fn share_chat() -> InboundView {
    read_payload("share_chat", r#"{"chat_id":"oc_shared"}"#)
}

fn share_user() -> InboundView {
    read_payload("share_user", r#"{"user_id":"ou_shared"}"#)
}

/// The message-level body before the tree answers; the transcript itself is
/// `forward::render_forward`'s (its own suite), which #1365 calls from here.
fn merge_forward() -> InboundView {
    read_payload("merge_forward", "{}")
}

fn interactive_inline() -> InboundView {
    read_payload(
        "interactive",
        r#"{"title":"","content_v2":[[{"tag":"text","text":"帮我看看这个报错"},{"tag":"img","image_key":"img_inline"}]]}"#,
    )
}

/// A CardKit wrapper whose prose and image key only the rendered view carries.
fn interactive_view() -> InboundView {
    let mut view = read_payload(
        "interactive",
        r#"{"json_card":"{\"schema\":\"2.0\",\"body\":{\"elements\":[]}}"}"#,
    );
    view.apply_card_view(quoted_view(&json!({
        "schema": "2.0",
        "body": { "elements": [
            { "tag": "markdown", "content": "**改动已合入**" },
            { "tag": "img", "img_key": "img_view" }
        ] }
    })));
    view
}

/// Feishu's legacy 1.0 fallback copy — title, upgrade-placeholder `img`, and
/// 「请升级至最新版本客户端」 — as a forwarded Card JSON 2.0 message carries it.
const LEGACY_FALLBACK: &str = r#"{"title":"✅ 完成","elements":[[{"tag":"img","image_key":"img_placeholder"},{"tag":"text","text":"请升级至最新版本客户端，以查看内容"}]]}"#;

/// A readable 1.0 card: one real image and no fallback copy (#1355).
const LEGACY_CARD: &str = r#"{"title":"截图","elements":[[{"tag":"img","image_key":"img_real"}]]}"#;

fn interactive_legacy() -> InboundView {
    let mut view = read_payload("interactive", LEGACY_FALLBACK);
    view.apply_card_view(quoted_view(&json!({
        "schema": "2.0",
        "body": { "elements": [ { "tag": "markdown", "content": "构建成功" } ] }
    })));
    view
}

fn system() -> InboundView {
    read_payload("system", r#"{"content":"{\"text\":\"群公告\"}"}"#)
}

fn unknown() -> InboundView {
    read_payload("calendar_event", r#"{"summary":"meeting"}"#)
}

// --- cells ----------------------------------------------------------------

#[test]
fn text_direct() {
    expect_cell(&text(), Path::Direct, "你好 cola", &[], &[]);
}

#[test]
fn text_quoted() {
    expect_cell(&text(), Path::Quoted, "[引用消息]:\n你好 cola", &[], &[]);
}

#[test]
fn text_row() {
    expect_cell(
        &text(),
        Path::ForwardRow,
        "[01-02 03:04] 成员 1: 你好 cola",
        &[],
        &[],
    );
}

#[test]
fn post_direct() {
    expect_cell(&post(), Path::Direct, POST_BODY, &["img_shot"], &["notes.txt"]);
}

#[test]
fn post_quoted() {
    expect_cell(&post(), Path::Quoted, POST_QUOTED, &["img_shot"], &["notes.txt"]);
}

#[test]
fn post_row() {
    expect_cell(&post(), Path::ForwardRow, POST_ROW, &[], &[]);
}

#[test]
fn image_direct() {
    expect_cell(&image(), Path::Direct, "[图片]", &["img_1"], &[]);
}

#[test]
fn image_quoted() {
    expect_cell(&image(), Path::Quoted, "[引用消息]:\n[图片]", &["img_1"], &[]);
}

#[test]
fn image_row() {
    expect_cell(
        &image(),
        Path::ForwardRow,
        "[01-02 03:04] 成员 1: [图片]",
        &[],
        &[],
    );
}

#[test]
fn file_direct() {
    expect_cell(&file(), Path::Direct, "[文件: spec.pdf]", &[], &["spec.pdf"]);
}

#[test]
fn file_quoted() {
    expect_cell(
        &file(),
        Path::Quoted,
        "[引用消息]:\n[文件: spec.pdf]",
        &[],
        &["spec.pdf"],
    );
}

#[test]
fn file_row() {
    expect_cell(
        &file(),
        Path::ForwardRow,
        "[01-02 03:04] 成员 1: [文件: spec.pdf]",
        &[],
        &[],
    );
}

#[test]
fn audio_direct() {
    expect_cell(&audio(), Path::Direct, "[语音]", &[], &[]);
}

#[test]
fn audio_quoted() {
    expect_cell(&audio(), Path::Quoted, "[引用消息]:\n[语音]", &[], &[]);
}

#[test]
fn audio_row() {
    expect_cell(
        &audio(),
        Path::ForwardRow,
        "[01-02 03:04] 成员 1: [语音]",
        &[],
        &[],
    );
}

#[test]
fn media_direct() {
    expect_cell(&media(), Path::Direct, "[视频]", &[], &[]);
}

#[test]
fn media_quoted() {
    expect_cell(&media(), Path::Quoted, "[引用消息]:\n[视频]", &[], &[]);
}

#[test]
fn media_row() {
    expect_cell(
        &media(),
        Path::ForwardRow,
        "[01-02 03:04] 成员 1: [视频]",
        &[],
        &[],
    );
}

#[test]
fn video_direct() {
    expect_cell(&video(), Path::Direct, "[视频]", &[], &[]);
}

#[test]
fn video_quoted() {
    expect_cell(&video(), Path::Quoted, "[引用消息]:\n[视频]", &[], &[]);
}

#[test]
fn video_row() {
    expect_cell(
        &video(),
        Path::ForwardRow,
        "[01-02 03:04] 成员 1: [视频]",
        &[],
        &[],
    );
}

#[test]
fn sticker_direct() {
    expect_cell(&sticker(), Path::Direct, "[表情]", &[], &[]);
}

#[test]
fn sticker_quoted() {
    expect_cell(&sticker(), Path::Quoted, "[引用消息]:\n[表情]", &[], &[]);
}

#[test]
fn sticker_row() {
    expect_cell(
        &sticker(),
        Path::ForwardRow,
        "[01-02 03:04] 成员 1: [表情]",
        &[],
        &[],
    );
}

#[test]
fn share_chat_direct() {
    expect_cell(&share_chat(), Path::Direct, "[分享]", &[], &[]);
}

#[test]
fn share_chat_quoted() {
    expect_cell(&share_chat(), Path::Quoted, "[引用消息]:\n[分享]", &[], &[]);
}

#[test]
fn share_chat_row() {
    expect_cell(
        &share_chat(),
        Path::ForwardRow,
        "[01-02 03:04] 成员 1: [分享]",
        &[],
        &[],
    );
}

#[test]
fn share_user_direct() {
    expect_cell(&share_user(), Path::Direct, "[分享]", &[], &[]);
}

#[test]
fn share_user_quoted() {
    expect_cell(&share_user(), Path::Quoted, "[引用消息]:\n[分享]", &[], &[]);
}

#[test]
fn share_user_row() {
    expect_cell(
        &share_user(),
        Path::ForwardRow,
        "[01-02 03:04] 成员 1: [分享]",
        &[],
        &[],
    );
}

#[test]
fn merge_forward_direct() {
    expect_cell(&merge_forward(), Path::Direct, "[合并转发]", &[], &[]);
}

#[test]
fn merge_forward_quoted() {
    expect_cell(
        &merge_forward(),
        Path::Quoted,
        "[引用消息]:\n[合并转发]",
        &[],
        &[],
    );
}

#[test]
fn merge_forward_row() {
    expect_cell(
        &merge_forward(),
        Path::ForwardRow,
        "[01-02 03:04] 成员 1: [合并转发]",
        &[],
        &[],
    );
}

#[test]
fn interactive_inline_direct() {
    expect_cell(
        &interactive_inline(),
        Path::Direct,
        "帮我看看这个报错",
        &["img_inline"],
        &[],
    );
}

#[test]
fn interactive_inline_quoted() {
    expect_cell(
        &interactive_inline(),
        Path::Quoted,
        "[引用消息]:\n帮我看看这个报错",
        &["img_inline"],
        &[],
    );
}

#[test]
fn interactive_inline_row() {
    expect_cell(
        &interactive_inline(),
        Path::ForwardRow,
        "[01-02 03:04] 成员 1: 帮我看看这个报错",
        &[],
        &[],
    );
}

/// The `[卡片]` label #1357 adds is absent today: the view's prose replaces the
/// body bare.
#[test]
fn interactive_view_direct() {
    expect_cell(
        &interactive_view(),
        Path::Direct,
        "**改动已合入**\n[图片]",
        &["img_view"],
        &[],
    );
}

#[test]
fn interactive_view_quoted() {
    expect_cell(
        &interactive_view(),
        Path::Quoted,
        "[引用消息]:\n**改动已合入**\n[图片]",
        &["img_view"],
        &[],
    );
}

#[test]
fn interactive_view_row() {
    expect_cell(
        &interactive_view(),
        Path::ForwardRow,
        "[01-02 03:04] 成员 1: **改动已合入**\n  [图片]",
        &[],
        &[],
    );
}

#[test]
fn interactive_legacy_direct() {
    expect_cell(&interactive_legacy(), Path::Direct, "构建成功", &[], &[]);
}

#[test]
fn interactive_legacy_quoted() {
    expect_cell(
        &interactive_legacy(),
        Path::Quoted,
        "[引用消息]:\n构建成功",
        &[],
        &[],
    );
}

#[test]
fn interactive_legacy_row() {
    expect_cell(
        &interactive_legacy(),
        Path::ForwardRow,
        "[01-02 03:04] 成员 1: 构建成功",
        &[],
        &[],
    );
}

#[test]
fn system_direct() {
    expect_notice(&system(), Path::Direct, "[其他消息]");
}

#[test]
fn system_quoted() {
    expect_notice(&system(), Path::Quoted, "[引用消息]:\n[其他消息]");
}

#[test]
fn system_row() {
    expect_notice(&system(), Path::ForwardRow, "[01-02 03:04] 成员 1: [其他消息]");
}

#[test]
fn unknown_direct() {
    expect_cell(&unknown(), Path::Direct, "[其他消息]", &[], &[]);
}

#[test]
fn unknown_quoted() {
    expect_cell(&unknown(), Path::Quoted, "[引用消息]:\n[其他消息]", &[], &[]);
}

#[test]
fn unknown_row() {
    expect_cell(
        &unknown(),
        Path::ForwardRow,
        "[01-02 03:04] 成员 1: [其他消息]",
        &[],
        &[],
    );
}

/// A notice's view is `Ignored` with no block (ADR-0131 §3), while today's path
/// still delivers the placeholder its `message_text` returns; #1365 flips the
/// row to 不读 (§C).
fn expect_notice(view: &InboundView, path: Path, body: &str) {
    assert_eq!(view.origin, Origin::Ignored);
    assert!(view.blocks.is_empty(), "an ignored notice contributes no block");
    expect_cell(view, path, body, &[], &[]);
}

// --- structural sub-shapes ------------------------------------------------

/// #1359's five-block shape glues adjacent fences into a six-backtick run; the
/// exact body is pinned by the `post_*` cells, this names the defect.
#[test]
fn post_fences_glue_today() {
    assert_eq!(post().body().matches("``````").count(), 2);
}

/// §4.2: a folded panel is skipped while unfolded prose exists, and a card
/// whose only content is folded still reads it.
#[test]
fn interactive_view_skips_folded_panels() {
    let read = |elements: serde_json::Value| {
        let mut view = read_payload("interactive", r#"{"json_card":"{}"}"#);
        view.apply_card_view(quoted_view(&json!({
            "schema": "2.0",
            "body": { "elements": elements }
        })));
        view.body()
    };
    assert_eq!(
        read(json!([
            { "tag": "markdown", "content": "结论" },
            { "tag": "collapsible_panel", "elements": [
                { "tag": "markdown", "content": "折叠的推理" }
            ] }
        ])),
        "结论"
    );
    assert_eq!(
        read(json!([
            { "tag": "collapsible_panel", "elements": [
                { "tag": "markdown", "content": "只有折叠" }
            ] }
        ])),
        "只有折叠"
    );
}

/// §5.2: the fallback illustration is decoration, so the raw payload's key is
/// filtered; a readable 1.0 card's own image is kept (#1355).
#[test]
fn interactive_legacy_refs() {
    assert!(
        interactive_legacy().images.is_empty(),
        "the fallback's upgrade illustration is decoration"
    );
    let view = read_payload("interactive", LEGACY_CARD);
    let keys: Vec<&str> = view.images.iter().map(|image| image.key.as_str()).collect();
    assert_eq!(keys, ["img_real"]);
}

/// An `interactive` with no readable shape — a keyless payload or unparseable
/// content — is still view-eligible (ADR-0131 §1: the reader decides whether a
/// rendered view is needed), exactly as today's `[其他消息]` sentinel did.
#[test]
fn interactive_unreadable_requests_the_view() {
    for content in [r#"{"some_key":"xyz"}"#, "not json"] {
        let view = read_payload("interactive", content);
        assert_eq!(view.origin, Origin::CardView, "{content}");
        assert_eq!(view.body(), UNREADABLE, "{content}");
    }
}

/// §4.4's reply marker is #1360's: `FetchedItem` carries no `parent_id` today,
/// so a reply renders as a plain row and the transcript has no marker line.
#[tokio::test]
async fn forward_reply_marker_absent() {
    let platform = Arc::new(crate::bridge::test_support::RecordingPlatform::new());
    let feishu: Arc<dyn Platform> = platform;
    let items = vec![
        fetched("om_root", None, "merge_forward", "{}"),
        fetched("om_reply", Some("om_root"), "text", r#"{"text":"收到"}"#),
    ];
    let rendered = render_forward(
        &feishu,
        "om_root",
        &items,
        tokio::time::Instant::now() + std::time::Duration::from_secs(1),
        |_| STAMP.to_string(),
    )
    .await
    .expect("the transcript renders");
    assert_eq!(rendered, "[01-02 03:04] 成员 1: 收到");
    assert!(
        !rendered.contains('↪'),
        "the reply marker arrives with #1360: {rendered}"
    );
}

fn fetched(id: &str, parent: Option<&str>, msg_type: &str, content: &str) -> FetchedItem {
    FetchedItem {
        message_id: id.into(),
        upper_message_id: parent.map(str::to_string),
        msg_type: msg_type.into(),
        content: content.into(),
        mentions: Vec::new(),
        sender_id: Some("ou_sender".into()),
        sender_type: Some("user".into()),
        create_time: Some(0),
    }
}

// --- exhaustiveness -------------------------------------------------------

/// Every kind's cell names, by kind: the match is exhaustive, so a new
/// [`MessageKind`] variant fails to compile until its cells are named here
/// (ADR-0131 §9, #1364 acceptance 1).
fn cells(kind: MessageKind) -> &'static [&'static str] {
    match kind {
        MessageKind::Text => &["text_direct", "text_quoted", "text_row"],
        MessageKind::Post => &["post_direct", "post_quoted", "post_row"],
        MessageKind::Image => &["image_direct", "image_quoted", "image_row"],
        MessageKind::File => &["file_direct", "file_quoted", "file_row"],
        MessageKind::Audio => &["audio_direct", "audio_quoted", "audio_row"],
        MessageKind::Media => &["media_direct", "media_quoted", "media_row"],
        MessageKind::Video => &["video_direct", "video_quoted", "video_row"],
        MessageKind::Sticker => &["sticker_direct", "sticker_quoted", "sticker_row"],
        MessageKind::ShareChat => &["share_chat_direct", "share_chat_quoted", "share_chat_row"],
        MessageKind::ShareUser => &["share_user_direct", "share_user_quoted", "share_user_row"],
        MessageKind::MergeForward => &[
            "merge_forward_direct",
            "merge_forward_quoted",
            "merge_forward_row",
        ],
        MessageKind::Interactive => &[
            "interactive_inline_direct",
            "interactive_inline_quoted",
            "interactive_inline_row",
            "interactive_view_direct",
            "interactive_view_quoted",
            "interactive_view_row",
            "interactive_legacy_direct",
            "interactive_legacy_quoted",
            "interactive_legacy_row",
        ],
        MessageKind::System => &["system_direct", "system_quoted", "system_row"],
        MessageKind::Unknown => &["unknown_direct", "unknown_quoted", "unknown_row"],
    }
}

const ALL_KINDS: [MessageKind; 14] = [
    MessageKind::Text,
    MessageKind::Post,
    MessageKind::Image,
    MessageKind::File,
    MessageKind::Audio,
    MessageKind::Media,
    MessageKind::Video,
    MessageKind::Sticker,
    MessageKind::ShareChat,
    MessageKind::ShareUser,
    MessageKind::MergeForward,
    MessageKind::Interactive,
    MessageKind::System,
    MessageKind::Unknown,
];

/// ADR-0131 §C has fourteen rows and 42 cells; the `interactive` row's three
/// cells are its nine sub-shape cases.
#[test]
fn every_kind_names_its_cells() {
    assert_eq!(ALL_KINDS.len(), 14);
    for kind in ALL_KINDS {
        assert!(cells(kind).len() >= 3, "{kind:?} names its cells");
    }
    let total: usize = ALL_KINDS.iter().map(|kind| cells(*kind).len()).sum();
    assert_eq!(total, 48, "42 cells, nine of them the interactive sub-shapes");
}

// --- the reader's own vocabulary -----------------------------------------

#[test]
fn a_block_renders_as_its_markdown() {
    let view = InboundView {
        kind: MessageKind::Post,
        origin: Origin::RichText,
        blocks: vec![
            Block::Prose("第一段".into()),
            Block::Code {
                lang: Some("rust".into()),
                body: "fn main() {}".into(),
            },
            Block::Marker("[图片]".into()),
            Block::Rule,
            Block::Reply {
                stamp: "01-02 03:04".into(),
                name: "李明".into(),
                excerpt: "上一行".into(),
            },
        ],
        images: Vec::new(),
        files: Vec::new(),
    };
    assert_eq!(
        view.body(),
        "第一段\n```rust\nfn main() {}\n```\n[图片]\n---\n↪ 回复 [01-02 03:04] 李明: 上一行"
    );
}

/// A fence is longer than any run inside it, so a body that already carries a
/// triple-backtick block cannot close the fence early (§4.1).
#[test]
fn a_code_fence_grows_past_its_body() {
    let block = Block::Code {
        lang: None,
        body: "```\ninner\n```".into(),
    };
    assert_eq!(block.render(), "````\n```\ninner\n```\n````");
}

/// Unparseable content degrades to each kind's own marker, never to raw JSON.
#[test]
fn every_kind_reads_without_a_payload() {
    for (msg_type, marker) in [
        ("text", UNREADABLE),
        ("post", UNREADABLE),
        ("image", "[图片]"),
        ("file", "[文件]"),
        ("audio", "[语音]"),
        ("media", "[视频]"),
        ("video", "[视频]"),
        ("sticker", "[表情]"),
        ("share_chat", "[分享]"),
        ("share_user", "[分享]"),
        ("merge_forward", "[合并转发]"),
        ("interactive", UNREADABLE),
        ("calendar_event", UNREADABLE),
    ] {
        assert_eq!(read_payload(msg_type, "not json").body(), marker, "{msg_type}");
    }
    assert_eq!(read_payload("system", "not json").body(), "");
}
