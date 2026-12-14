//! ADR-0131 §C's matrix, executable: one case per cell, named `<kind>_<path>`,
//! asserting the exact body and refs the path renders. The `interactive` row
//! carries its three sub-shapes (inline wrapper, rendered view, legacy
//! fallback), and the structural cases pin the shapes a gap ticket flips
//! (#1355, #1357, #1359, #1360) or the reader's own decision (#1365). A
//! behaviour change flips one case; a case is never edited to match new
//! behaviour silently.

use super::*;
use crate::feishu::Platform;
use crate::feishu::card::quote::{QuotedView, quoted_view};
use crate::feishu::client::FetchedItem;
use crate::feishu::event::{Mention, MentionId};
use crate::feishu::forward::render_forward;
use serde_json::json;
use std::sync::Arc;

/// The stamp and label every row cell carries: the clock and roster are
/// `forward`'s (ADR-0131 §4.3), so the matrix only applies them.
const STAMP: &str = "01-02 03:04";
const LABEL: &str = "成员 1";

/// What one path makes of a view is [`render`]'s job; the row header (stamp and
/// roster) stays `forward`'s, so a cell applies it after the render.
fn expect_cell(view: &InboundView, path: Path, body: &str, images: &[&str], files: &[&str]) {
    let rendered = render(view, path);
    let text = match path {
        Path::ForwardRow => row(&rendered.text),
        Path::Direct | Path::Quoted => rendered.text,
    };
    assert_eq!(text, body);
    let keys: Vec<&str> = rendered.images.iter().map(String::as_str).collect();
    assert_eq!(keys, images);
    let names: Vec<&str> = rendered.files.iter().map(|file| file.name.as_str()).collect();
    assert_eq!(names, files);
}

/// One forwarded row: `[stamp] label: 首行`, continuation lines indented two
/// spaces. The same writer `forward` uses, so the hoist of a fence inside a
/// row (ADR-0131 §4.3) is asserted here exactly as it is delivered. Nesting,
/// truncation and the roster stay `forward`'s.
fn row(body: &str) -> String {
    let mut lines = Vec::new();
    crate::feishu::forward::push_lines(&mut lines, "", STAMP, LABEL, body);
    lines.join("\n")
}

// --- fixtures -------------------------------------------------------------

fn text() -> InboundView {
    read_payload("text", r#"{"text":"你好 cola"}"#)
}

/// #1359's five-block `post`, plus one `img` paragraph and one `files[]`
/// entry: the outer rows are the block boundaries (the prose line and the
/// image marker on their own lines, then each `md` block verbatim), and the
/// file marker is appended after every paragraph (#1359; ADR-0131 §3, §4.1,
/// §5.1). Feishu requires an image element to be its own paragraph.
const POST: &str = r#"{"title":"","content_v2":[[{"tag":"md","text":"💻 terminal"}],[{"tag":"img","image_key":"img_shot"}],[{"tag":"md","text":"```\ncurl -sS example.test\n```"}],[{"tag":"md","text":"```\ncd /repo && cargo test\n```"}],[{"tag":"md","text":"```\necho done\n```"}],[{"tag":"md","text":"🐍 Running code"}]],"files":[{"file_key":"fk_notes","file_name":"notes.txt","is_folder":false}]}"#;
const POST_BODY: &str = concat!(
    "💻 terminal\n",
    "[图片]\n",
    "```\n",
    "curl -sS example.test\n",
    "```\n",
    "```\n",
    "cd /repo && cargo test\n",
    "```\n",
    "```\n",
    "echo done\n",
    "```\n",
    "🐍 Running code\n",
    "[文件: notes.txt]",
);
const POST_QUOTED: &str = concat!(
    "[引用消息]:\n",
    "💻 terminal\n",
    "[图片]\n",
    "```\n",
    "curl -sS example.test\n",
    "```\n",
    "```\n",
    "cd /repo && cargo test\n",
    "```\n",
    "```\n",
    "echo done\n",
    "```\n",
    "🐍 Running code\n",
    "[文件: notes.txt]",
);
const POST_ROW: &str = concat!(
    "[01-02 03:04] 成员 1: 💻 terminal\n",
    "  [图片]\n",
    "```\n",
    "curl -sS example.test\n",
    "```\n",
    "```\n",
    "cd /repo && cargo test\n",
    "```\n",
    "```\n",
    "echo done\n",
    "```\n",
    "  🐍 Running code\n",
    "  [文件: notes.txt]",
);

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

/// The view a successful share-name lookup hands the path (#1366): the reader's
/// marker, with the name folded in by the same pure step `hydrate` runs.
fn named_share_chat() -> InboundView {
    let mut view = share_chat();
    view.apply_share_name(Some("产品群"));
    view
}

fn named_share_user() -> InboundView {
    let mut view = share_user();
    view.apply_share_name(Some("李明"));
    view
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

/// A rendered view whose prose opens with a fence: the shape a label pasted in
/// front of it would turn into a mid-line opener (ADR-0131 §4.3).
fn fenced_view() -> InboundView {
    let mut view = read_payload("interactive", r#"{"json_card":"{}"}"#);
    view.apply_card_view(quoted_view(&json!({
        "schema": "2.0",
        "body": { "elements": [
            { "tag": "markdown", "content": "```\ncode\n```" }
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
    expect_cell(&named_share_chat(), Path::Direct, "[分享: 产品群]", &[], &[]);
}

#[test]
fn share_chat_quoted() {
    expect_cell(
        &named_share_chat(),
        Path::Quoted,
        "[引用消息]:\n[分享: 产品群]",
        &[],
        &[],
    );
}

#[test]
fn share_chat_row() {
    expect_cell(
        &named_share_chat(),
        Path::ForwardRow,
        "[01-02 03:04] 成员 1: [分享: 产品群]",
        &[],
        &[],
    );
}

#[test]
fn share_user_direct() {
    expect_cell(&named_share_user(), Path::Direct, "[分享: 李明]", &[], &[]);
}

#[test]
fn share_user_quoted() {
    expect_cell(
        &named_share_user(),
        Path::Quoted,
        "[引用消息]:\n[分享: 李明]",
        &[],
        &[],
    );
}

#[test]
fn share_user_row() {
    expect_cell(
        &named_share_user(),
        Path::ForwardRow,
        "[01-02 03:04] 成员 1: [分享: 李明]",
        &[],
        &[],
    );
}

/// §3/#1366: a share whose lookup fails, or whose payload carries no id, keeps
/// the bare marker on every path — and no id ever reaches the text.
#[test]
fn an_unnamed_share_keeps_the_marker_on_every_path() {
    for view in [
        share_chat(),
        share_user(),
        read_payload("share_chat", r#"{"chat_id":""}"#),
    ] {
        assert_eq!(render(&view, Path::Direct).text, "[分享]");
        assert_eq!(render(&view, Path::Quoted).text, "[引用消息]:\n[分享]");
        assert_eq!(render(&view, Path::ForwardRow).text, "[分享]");
        for path in [Path::Direct, Path::Quoted, Path::ForwardRow] {
            let text = render(&view, path).text;
            assert!(!text.contains("oc_shared"), "{text}");
            assert!(!text.contains("ou_shared"), "{text}");
        }
    }
}

/// §3/#1366: the bounded lookup names both share kinds on the direct and quoted
/// paths; the id stays cola's read key.
#[tokio::test]
async fn a_share_name_hydrates_on_the_direct_and_quoted_paths() {
    use crate::bridge::test_support::RecordingPlatform;

    let mut platform = RecordingPlatform::new();
    platform.chat_names.insert("oc_shared".into(), "产品群".into());
    platform.user_names.insert("ou_shared".into(), "李明".into());
    let feishu: Arc<dyn Platform> = Arc::new(platform);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);

    let mut chat = share_chat();
    hydrate(&feishu, &mut chat, "om_share", None, deadline).await;
    expect_cell(&chat, Path::Direct, "[分享: 产品群]", &[], &[]);
    expect_cell(&chat, Path::Quoted, "[引用消息]:\n[分享: 产品群]", &[], &[]);

    let mut user = share_user();
    hydrate(&feishu, &mut user, "om_share", None, deadline).await;
    expect_cell(&user, Path::Direct, "[分享: 李明]", &[], &[]);
    expect_cell(&user, Path::Quoted, "[引用消息]:\n[分享: 李明]", &[], &[]);
}

/// §3/#1366: a spent deadline issues no lookup and still renders the share — the
/// message is never dropped for a name.
#[tokio::test]
async fn a_spent_deadline_keeps_the_unnamed_share() {
    use crate::bridge::test_support::RecordingPlatform;

    let platform = Arc::new(RecordingPlatform::new());
    let feishu: Arc<dyn Platform> = platform.clone();
    let mut view = share_user();
    hydrate(
        &feishu,
        &mut view,
        "om_share",
        None,
        tokio::time::Instant::now() - std::time::Duration::from_secs(1),
    )
    .await;
    expect_cell(&view, Path::Direct, "[分享]", &[], &[]);
    assert!(
        platform.user_name_calls.lock().unwrap().is_empty(),
        "a spent deadline must not issue a request"
    );
}

/// §3/#1366: a lookup that outlives the 500 ms budget keeps `[分享]` and the
/// message — the share is never dropped for a name.
#[tokio::test]
async fn a_slow_share_lookup_keeps_the_unnamed_share() {
    use crate::bridge::test_support::RecordingPlatform;

    let mut platform = RecordingPlatform::new();
    platform.user_names.insert("ou_shared".into(), "李明".into());
    platform.user_name_delay = std::sync::Mutex::new(Some(std::time::Duration::from_secs(5)));
    let feishu: Arc<dyn Platform> = Arc::new(platform);
    let mut view = share_user();
    let started = std::time::Instant::now();
    hydrate(
        &feishu,
        &mut view,
        "om_share",
        None,
        tokio::time::Instant::now() + std::time::Duration::from_secs(2),
    )
    .await;
    expect_cell(&view, Path::Direct, "[分享]", &[], &[]);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "the lookup is capped by NAME_LOOKUP_BUDGET, not the caller's deadline"
    );
}

/// §3/#1366: a share row inside a forwarded transcript takes the same name; a
/// lookup that answers nothing keeps `[分享]` without dropping the row.
#[tokio::test]
async fn a_share_row_hydrates_and_a_failed_lookup_keeps_the_row() {
    use crate::bridge::test_support::RecordingPlatform;

    let mut platform = RecordingPlatform::new();
    platform.chat_names.insert("oc_shared".into(), "产品群".into());
    let feishu: Arc<dyn Platform> = Arc::new(platform);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
    let items = vec![
        fetched("om_root", None, "merge_forward", "{}"),
        fetched(
            "om_a",
            Some("om_root"),
            "share_chat",
            r#"{"chat_id":"oc_shared"}"#,
        ),
    ];
    let rendered = transcript(
        &render_forward(&feishu, "om_root", &items, deadline, |_| STAMP.to_string())
            .await
            .expect("the transcript renders"),
    );
    assert_eq!(
        rendered,
        "[合并转发]\n[01-02 03:04] 成员 1: [分享: 产品群]\n（共 1 条）"
    );

    let unresolved = vec![
        fetched("om_root", None, "merge_forward", "{}"),
        fetched(
            "om_fail",
            Some("om_root"),
            "share_chat",
            r#"{"chat_id":"oc_missing"}"#,
        ),
    ];
    let rendered = transcript(
        &render_forward(&feishu, "om_root", &unresolved, deadline, |_| STAMP.to_string())
            .await
            .expect("the transcript renders"),
    );
    assert_eq!(rendered, "[合并转发]\n[01-02 03:04] 成员 1: [分享]\n（共 1 条）");
    assert!(!rendered.contains("oc_missing"));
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

/// §4.4 / §C's `merge_forward_row`: a nested forward rendered as a row carries
/// its reply marker like any other row, then `[合并转发]` on the continuation
/// line and its children one indent deeper (#1360).
#[tokio::test]
async fn merge_forward_row() {
    let platform = Arc::new(crate::bridge::test_support::RecordingPlatform::new());
    let feishu: Arc<dyn Platform> = platform;
    let mut nested = fetched("om_f1", Some("om_root"), "merge_forward", "{}");
    nested.parent_id = Some("om_a".into());
    let items = vec![
        fetched("om_root", None, "merge_forward", "{}"),
        fetched("om_a", Some("om_root"), "text", r#"{"text":"父行"}"#),
        nested,
        fetched("om_f2", Some("om_f1"), "text", r#"{"text":"嵌套内容"}"#),
    ];
    let rendered = transcript(
        &render_forward(
            &feishu,
            "om_root",
            &items,
            tokio::time::Instant::now() + std::time::Duration::from_secs(1),
            |_| STAMP.to_string(),
        )
        .await
        .expect("the transcript renders"),
    );
    assert_eq!(
        rendered,
        concat!(
            "[合并转发]\n",
            "[01-02 03:04] 成员 1: 父行\n",
            "[01-02 03:04] 成员 1: ↪ 回复 [01-02 03:04] 成员 1: 父行\n",
            "  [合并转发]\n",
            "  [01-02 03:04] 成员 1: 嵌套内容\n",
            "（共 3 条）",
        )
    );
}

#[test]
fn interactive_inline_direct() {
    expect_cell(
        &interactive_inline(),
        Path::Direct,
        "帮我看看这个报错[图片]",
        &["img_inline"],
        &[],
    );
}

#[test]
fn interactive_inline_quoted() {
    expect_cell(
        &interactive_inline(),
        Path::Quoted,
        "[引用消息]:\n帮我看看这个报错[图片]",
        &["img_inline"],
        &[],
    );
}

#[test]
fn interactive_inline_row() {
    expect_cell(
        &interactive_inline(),
        Path::ForwardRow,
        "[01-02 03:04] 成员 1: 帮我看看这个报错[图片]",
        &[],
        &[],
    );
}

/// ADR-0131 §6: a rendered card view leads with the literal `[卡片] `, applied
/// where the view folds into the body so every path inherits it. A prose that
/// opens a fenced block takes the label on its own line instead
/// (`interactive_view_leading_fence_keeps_column_zero`).
#[test]
fn interactive_view_direct() {
    expect_cell(
        &interactive_view(),
        Path::Direct,
        "[卡片] **改动已合入**\n[图片]",
        &["img_view"],
        &[],
    );
}

#[test]
fn interactive_view_quoted() {
    expect_cell(
        &interactive_view(),
        Path::Quoted,
        "[引用消息]:\n[卡片] **改动已合入**\n[图片]",
        &["img_view"],
        &[],
    );
}

#[test]
fn interactive_view_row() {
    expect_cell(
        &interactive_view(),
        Path::ForwardRow,
        "[01-02 03:04] 成员 1: [卡片] **改动已合入**\n  [图片]",
        &[],
        &[],
    );
}

#[test]
fn interactive_legacy_direct() {
    expect_cell(&interactive_legacy(), Path::Direct, "[卡片] 构建成功", &[], &[]);
}

#[test]
fn interactive_legacy_quoted() {
    expect_cell(
        &interactive_legacy(),
        Path::Quoted,
        "[引用消息]:\n[卡片] 构建成功",
        &[],
        &[],
    );
}

#[test]
fn interactive_legacy_row() {
    expect_cell(
        &interactive_legacy(),
        Path::ForwardRow,
        "[01-02 03:04] 成员 1: [卡片] 构建成功",
        &[],
        &[],
    );
}

#[test]
fn system_direct() {
    expect_notice(&system(), Path::Direct);
}

#[test]
fn system_quoted() {
    expect_notice(&system(), Path::Quoted);
}

#[test]
fn system_row() {
    expect_notice(&system(), Path::ForwardRow);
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

/// A notice's view is `Ignored` with no block (ADR-0131 §3): every path
/// renders nothing — no prompt text and no refs — so `deliver_message` has
/// nothing to hand the bridge (the `system_*` cells are 不读, §C).
fn expect_notice(view: &InboundView, path: Path) {
    assert_eq!(view.origin, Origin::Ignored);
    assert!(view.blocks.is_empty(), "an ignored notice contributes no block");
    let rendered = render(view, path);
    assert_eq!(rendered.text, "", "a notice is not delivered");
    assert!(rendered.images.is_empty());
    assert!(rendered.files.is_empty());
}

// --- structural sub-shapes ------------------------------------------------

/// AC1 (#1359): the five outer rows are five block lines — the prose line,
/// then each `md` block verbatim — every fence opens and closes on its own
/// line, and no run of backticks is longer than three, so the six-backtick
/// glue is gone (ADR-0131 §4.1).
#[test]
fn post_fences_never_glue() {
    let body = post().body();
    assert_eq!(body, POST_BODY);
    let longest = body.split(|c| c != '`').map(str::len).max().unwrap_or_default();
    assert_eq!(longest, 3, "no fence run exceeds one fence: {body}");
    assert_eq!(
        body.lines().filter(|line| *line == "```").count(),
        6,
        "three code blocks each open and close with their own fence: {body}"
    );
    assert_eq!(
        body.lines().next(),
        Some("💻 terminal"),
        "the prose line stands alone first"
    );
    assert!(
        body.lines().any(|line| line == "[图片]"),
        "the image marker keeps its paragraph: {body}"
    );
    for block in ["curl -sS example.test", "cd /repo && cargo test", "echo done"] {
        assert!(body.contains(&format!("\n{block}\n")), "{block}: {body}");
    }
}

/// AC2 (#1359): the outer row is the block boundary, so two `text` runs in one
/// row stay one line while a second row starts a new one (ADR-0131 §3).
#[test]
fn post_text_runs_in_one_row_stay_one_line() {
    let view = read_payload(
        "post",
        r#"{"content":[[{"tag":"text","text":"按目前能查到的数据："},{"tag":"text","text":"没有 6.3 Astra…"}],[{"tag":"text","text":"第二段"}]]}"#,
    );
    assert_eq!(view.body(), "按目前能查到的数据：没有 6.3 Astra…\n第二段");
}

/// The top-level `title` leads the body as its own line (#1359; ADR-0131 §3).
#[test]
fn post_title_leads_the_body() {
    let view = read_payload(
        "post",
        r#"{"title":"终端记录","content":[[{"tag":"text","text":"正文"}]]}"#,
    );
    assert_eq!(view.body(), "终端记录\n正文");
}

/// A `code_block` becomes a fenced block whose fence is one longer than any
/// backtick run inside it, with its language on the opener (ADR-0131 §4.1).
#[test]
fn post_code_block_fences_past_its_body() {
    let view = read_payload(
        "post",
        r#"{"content":[[{"tag":"code_block","language":"md","text":"```\ninner\n```"}]]}"#,
    );
    assert_eq!(view.body(), "````md\n```\ninner\n```\n````");
}

/// A code block is literal text (#1359 review): a live mention-strip pass
/// leaves its body exactly as authored — no placeholder replacement and no
/// `trim()` of the first line's indentation. The `at` row makes the strip path
/// live, as a received `post` always does.
#[test]
fn post_code_block_survives_mention_stripping() {
    let mut view = read_payload(
        "post",
        r#"{"content":[[{"tag":"at","user_id":"@_user_1"}],[{"tag":"code_block","language":"python","text":"    return x\nif @_user_1:\n    pass"}]]}"#,
    );
    view.strip_mentions(
        &[crate::feishu::event::Mention {
            key: Some("@_user_1".into()),
            id: Some(crate::feishu::event::MentionId {
                open_id: Some("ou_li".into()),
            }),
            name: Some("李明".into()),
        }],
        "",
    );
    assert_eq!(
        view.body(),
        "@李明\n```python\n    return x\nif @_user_1:\n    pass\n```"
    );
}

/// `a` becomes `[text](href)` and an empty href keeps the text alone; `at`
/// keeps its placeholder for `strip_mentions`; the inline markers keep their
/// paragraph position (ADR-0131 §3, §5.1).
#[test]
fn post_links_mentions_and_markers_keep_their_place() {
    let view = read_payload(
        "post",
        r#"{"content":[[{"tag":"text","text":"见 "},{"tag":"a","text":"文档","href":"https://example.test"},{"tag":"a","text":"无链接","href":""},{"tag":"at","user_id":"@_user_1"},{"tag":"img","image_key":"img_pos"},{"tag":"media","file_key":"fk_video"},{"tag":"emotion","emoji_type":"SMILE"}]]}"#,
    );
    assert_eq!(
        view.body(),
        "见 [文档](https://example.test)无链接@_user_1[图片][视频][表情]"
    );
    assert!(view.files.is_empty(), "media carries no downloadable ref");
    let keys: Vec<&str> = view.images.iter().map(|image| image.key.as_str()).collect();
    assert_eq!(keys, ["img_pos"]);
}

/// An `hr` is a rule block on its own line, between the prose rows (ADR-0131
/// §3).
#[test]
fn post_hr_is_a_rule_line() {
    let view = read_payload(
        "post",
        r#"{"content":[[{"tag":"text","text":"上"}],[{"tag":"hr"}],[{"tag":"text","text":"下"}]]}"#,
    );
    assert_eq!(view.body(), "上\n---\n下");
}

/// `files[]` appends one `[文件: name]` line after every paragraph — including
/// a captioned post, the gap the old early return left (#1359; ADR-0131 §3).
#[test]
fn post_files_follow_the_caption() {
    let view = read_payload(
        "post",
        r#"{"content":[[{"tag":"text","text":"说明"}]],"files":[{"file_key":"fk_a","file_name":"a.pdf","is_folder":false},{"file_key":"fk_b","file_name":"b.md","is_folder":false}]}"#,
    );
    assert_eq!(view.body(), "说明\n[文件: a.pdf]\n[文件: b.md]");
    let names: Vec<&str> = view.files.iter().map(|file| file.name.as_str()).collect();
    assert_eq!(names, ["a.pdf", "b.md"]);
}

/// `content_v2` is the one representation walked when both keys are present,
/// so no body is counted twice (#1359 acceptance 5; ADR-0131 §3).
#[test]
fn post_reads_only_content_v2() {
    let view = read_payload(
        "post",
        r#"{"content":[[{"tag":"text","text":"旧"}]],"content_v2":[[{"tag":"text","text":"新"}]]}"#,
    );
    assert_eq!(view.body(), "新");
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
        "[卡片] 结论"
    );
    assert_eq!(
        read(json!([
            { "tag": "collapsible_panel", "elements": [
                { "tag": "markdown", "content": "只有折叠" }
            ] }
        ])),
        "[卡片] 只有折叠"
    );
}

/// §4.3: the label never hides a leading fence — it takes its own line, so the
/// opener stays at column 0 and the quote's closing fence stays closed.
#[test]
fn interactive_view_leading_fence_keeps_column_zero() {
    let view = fenced_view();
    assert_eq!(render(&view, Path::Direct).text, "[卡片]\n```\ncode\n```");
    assert_eq!(
        render(&view, Path::Quoted).text,
        "[引用消息]:\n[卡片]\n```\ncode\n```"
    );
}

/// §4.3: through the real row writer, the label's own line lets `push_lines`
/// hoist the fence to column 0, and the next row still starts its own line.
#[test]
fn interactive_view_row_hoists_its_leading_fence() {
    let body = render(&fenced_view(), Path::ForwardRow).text;
    let mut lines = Vec::new();
    crate::feishu::forward::push_lines(&mut lines, "", STAMP, LABEL, &body);
    crate::feishu::forward::push_lines(&mut lines, "", STAMP, LABEL, "后一行");
    assert_eq!(
        lines.join("\n"),
        concat!(
            "[01-02 03:04] 成员 1: [卡片]\n",
            "```\n",
            "code\n",
            "```\n",
            "[01-02 03:04] 成员 1: 后一行",
        )
    );
}

/// §6: a view that yields no prose contributes no label — the per-type
/// placeholder stands on every path.
#[test]
fn interactive_view_without_prose_keeps_the_placeholder() {
    let mut view = read_payload("interactive", r#"{"json_card":"{}"}"#);
    view.apply_card_view(QuotedView {
        schema: None,
        text: None,
        image_keys: Vec::new(),
    });
    assert_eq!(view.origin, Origin::CardView);
    expect_cell(&view, Path::Direct, UNREADABLE, &[], &[]);
    expect_cell(&view, Path::Quoted, "[引用消息]:\n[其他消息]", &[], &[]);
    expect_cell(
        &view,
        Path::ForwardRow,
        "[01-02 03:04] 成员 1: [其他消息]",
        &[],
        &[],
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

/// §5.2 (#1355): the upgrade sentence only suppresses the illustration when it
/// is the fallback copy's element text. The same sentence in the card's
/// `title` is not prose the reader shows, so a real 1.0 image is kept.
#[test]
fn the_upgrade_phrase_in_a_title_keeps_the_real_image() {
    let titled = read_payload(
        "interactive",
        r#"{"title":"请升级至最新版本客户端，以查看内容","elements":[[{"tag":"img","image_key":"img_real"}]]}"#,
    );
    let keys: Vec<&str> = titled.images.iter().map(|image| image.key.as_str()).collect();
    assert_eq!(keys, ["img_real"]);

    let fallback = read_payload("interactive", LEGACY_FALLBACK);
    assert!(
        fallback.images.is_empty(),
        "the fallback copy's element text still suppresses the illustration"
    );
}

/// §5.2 (#1355): a real 1.0 card may quote the upgrade sentence as its own
/// prose; only a payload whose *sole* non-empty element text is the sentence is
/// the fallback. The card's own second text keeps the image.
#[test]
fn a_real_1_0_card_with_its_own_prose_keeps_its_image() {
    let view = read_payload(
        "interactive",
        r#"{"elements":[[{"tag":"img","image_key":"img_real"},{"tag":"text","text":"请升级至最新版本客户端，以查看内容"},{"tag":"text","text":"作者自己的说明"}]]}"#,
    );
    let keys: Vec<&str> = view.images.iter().map(|image| image.key.as_str()).collect();
    assert_eq!(keys, ["img_real"]);
}

/// §5.2 (#1355): the fallback is a fixed sentence, not a prefix. A card text
/// that continues past the sentence with the author's own prose keeps its
/// image (the gate's input).
#[test]
fn the_fallback_sentence_with_authors_prose_keeps_the_image() {
    let view = read_payload(
        "interactive",
        r#"{"elements":[[{"tag":"img","image_key":"img_real"},{"tag":"text","text":"请升级至最新版本客户端，以查看内容；请看附件"}]]}"#,
    );
    let keys: Vec<&str> = view.images.iter().map(|image| image.key.as_str()).collect();
    assert_eq!(keys, ["img_real"]);
}

/// §5.2 (#1355): the comma-less variant is the same fixed fallback sentence and
/// drops its illustration.
#[test]
fn the_comma_less_fallback_sentence_drops_the_image() {
    let view = read_payload(
        "interactive",
        r#"{"elements":[[{"tag":"img","image_key":"img_placeholder"},{"tag":"text","text":"请升级至最新版本客户端以查看内容"},{"tag":"text","text":""}]]}"#,
    );
    assert!(
        view.images.is_empty(),
        "the comma-less fallback copy still filters its illustration"
    );
}

/// §5.2: a served 2.0 view proves the raw payload was the fallback, so its raw
/// key is decoration even when the text was not the fixed sentence.
#[test]
fn a_2_0_view_drops_the_raw_payload_image() {
    let mut view = read_payload(
        "interactive",
        r#"{"elements":[[{"tag":"img","image_key":"img_placeholder"},{"tag":"text","text":"随便什么"}]]}"#,
    );
    assert_eq!(view.images.len(), 1);
    view.apply_card_view(quoted_view(&json!({
        "schema": "2.0",
        "body": { "elements": [ { "tag": "markdown", "content": "卡片正文" } ] }
    })));
    assert!(
        view.images.is_empty(),
        "a 2.0 view's raw keys are the fallback's decoration"
    );
}

/// §5.2: a served 1.0 view carries no schema, so the raw payload's own image is
/// the card's and stays.
#[test]
fn a_1_0_view_keeps_the_raw_payload_image() {
    let mut view = read_payload("interactive", LEGACY_CARD);
    view.apply_card_view(quoted_view(&json!({
        "config": {},
        "elements": [ { "tag": "markdown", "content": "截图如下" } ]
    })));
    let keys: Vec<&str> = view.images.iter().map(|image| image.key.as_str()).collect();
    assert_eq!(keys, ["img_real"]);
}

/// §5.2 (#1355): an inline wrapper is the user's typed text, not the legacy
/// fallback copy — a real image stays a ref even when the prose carries the
/// upgrade sentence.
#[test]
fn an_inline_wrapper_with_the_upgrade_phrase_keeps_its_image() {
    let view = read_payload(
        "interactive",
        r#"{"content_v2":[[{"tag":"text","text":"请升级至最新版本客户端，以查看内容"},{"tag":"img","image_key":"img_real"}]]}"#,
    );
    assert_eq!(view.origin, Origin::InlineCard);
    let keys: Vec<&str> = view.images.iter().map(|image| image.key.as_str()).collect();
    assert_eq!(keys, ["img_real"]);
}

/// §5.2: an inline wrapper without the phrase keeps its image too — the filter
/// must not over-scope to every inline card.
#[test]
fn an_inline_wrapper_without_the_phrase_keeps_its_image() {
    let view = read_payload(
        "interactive",
        r#"{"content_v2":[[{"tag":"text","text":"普通文本"},{"tag":"img","image_key":"img_plain"}]]}"#,
    );
    assert_eq!(view.origin, Origin::InlineCard);
    let keys: Vec<&str> = view.images.iter().map(|image| image.key.as_str()).collect();
    assert_eq!(keys, ["img_plain"]);
}

/// An `interactive` with no readable shape — a keyless payload or unparseable
/// content — is still view-eligible: the reader marks the shape `Origin::CardView`
/// (ADR-0131 §1, §3), never because of a rendered string.
#[test]
fn interactive_unreadable_requests_the_view() {
    for content in [r#"{"some_key":"xyz"}"#, "not json"] {
        let view = read_payload("interactive", content);
        assert_eq!(view.origin, Origin::CardView, "{content}");
        assert_eq!(view.body(), UNREADABLE, "{content}");
        assert!(view.wants_card_view(), "{content}");
    }
}

/// The shape, not the rendered body, decides whether a view is still due: an
/// inline wrapper with an image but no readable text is `Origin::CardView` and
/// still requests the view, while an inline wrapper with text stays
/// `Origin::InlineCard` and does not.
#[test]
fn an_inline_card_with_no_text_still_requests_the_view() {
    let view = read_payload(
        "interactive",
        r#"{"content_v2":[[{"tag":"img","image_key":"img_only"}]]}"#,
    );
    assert_eq!(view.origin, Origin::CardView);
    assert_eq!(view.body(), UNREADABLE);
    assert!(view.wants_card_view());

    let view = read_payload(
        "interactive",
        r#"{"content_v2":[[{"tag":"text","text":"typed"}]]}"#,
    );
    assert_eq!(view.origin, Origin::InlineCard);
    assert!(!view.wants_card_view());
}

/// §5.1: the inline wrapper is the same row shape as `post`. An `img` keeps its
/// `[图片]` position and its ref, an `a` renders as markdown, and a top-level
/// `files[]` entry appends one `[文件: name]` line after the paragraphs.
#[test]
fn an_inline_card_keeps_image_link_and_file_markers() {
    let view = read_payload(
        "interactive",
        r#"{"content_v2":[[{"tag":"text","text":"看这个 "},{"tag":"a","text":"日志","href":"https://example.test/log"},{"tag":"img","image_key":"img_inline"}]],"files":[{"file_key":"fk_notes","file_name":"notes.txt","is_folder":false}]}"#,
    );
    assert_eq!(view.origin, Origin::InlineCard);
    assert_eq!(
        view.body(),
        "看这个 [日志](https://example.test/log)[图片]\n[文件: notes.txt]"
    );
    let keys: Vec<&str> = view.images.iter().map(|image| image.key.as_str()).collect();
    assert_eq!(keys, ["img_inline"]);
    assert_eq!(view.files.len(), 1);
}

/// §5.1: a hydrated card view replaces the body, but its top-level `files[]`
/// still contribute their markers after the prose. Direct and quoted attach
/// the file; a forward row keeps the marker even though it attaches nothing.
#[test]
fn a_card_view_keeps_its_file_markers() {
    let mut view = read_payload(
        "interactive",
        r#"{"json_card":"{}","files":[{"file_key":"fk_a","file_name":"a.txt","is_folder":false}]}"#,
    );
    view.apply_card_view(quoted_view(&json!({
        "schema": "2.0",
        "body": { "elements": [ { "tag": "markdown", "content": "卡片正文" } ] }
    })));
    assert_eq!(
        view.body().matches("[文件: a.txt]").count(),
        1,
        "a successful view appends the marker exactly once"
    );
    expect_cell(
        &view,
        Path::Direct,
        "[卡片] 卡片正文\n[文件: a.txt]",
        &[],
        &["a.txt"],
    );
    expect_cell(
        &view,
        Path::Quoted,
        "[引用消息]:\n[卡片] 卡片正文\n[文件: a.txt]",
        &[],
        &["a.txt"],
    );
    expect_cell(
        &view,
        Path::ForwardRow,
        "[01-02 03:04] 成员 1: [卡片] 卡片正文\n  [文件: a.txt]",
        &[],
        &[],
    );
}

/// §5.1: a failed card-view read still leaves the payload's file markers in
/// the body; the file can attach even when the prose cannot be fetched.
#[tokio::test]
async fn a_failed_card_view_still_marks_its_files() {
    use crate::bridge::test_support::RecordingPlatform;

    let platform = Arc::new(RecordingPlatform::new());
    let feishu: Arc<dyn Platform> = platform;
    let mut view = read_payload(
        "interactive",
        r#"{"json_card":"{}","files":[{"file_key":"fk_a","file_name":"a.txt","is_folder":false}]}"#,
    );
    hydrate_card(
        &feishu,
        &mut view,
        "om_card",
        tokio::time::Instant::now() + std::time::Duration::from_secs(1),
    )
    .await;
    assert_eq!(view.body(), "[其他消息]\n[文件: a.txt]");
    assert_eq!(view.body().matches("[文件: a.txt]").count(), 1);
}

/// §3/§4.1: mention cleanup replaces tokens only — neither edge is trimmed, so
/// two spaces before the join separator remain a CommonMark hard break.
#[test]
fn an_md_hard_break_survives_mention_stripping() {
    let mut view = read_payload(
        "post",
        r#"{"content_v2":[[{"tag":"text","text":"@_user_1 第一段"}],[{"tag":"md","text":"第二段  "}],[{"tag":"text","text":"第三段"}]]}"#,
    );
    let mentions = vec![Mention {
        key: Some("@_user_1".into()),
        id: Some(MentionId {
            open_id: Some("ou_li".into()),
        }),
        name: Some("李明".into()),
    }];
    view.strip_mentions(&mentions, "ou_bot");
    assert_eq!(view.body(), "@李明 第一段\n第二段  \n第三段");
}

/// §3/§4.1: four leading spaces on an `md` block are an indented code block;
/// mention cleanup must not trim them away.
#[test]
fn an_md_indented_code_block_survives_mention_stripping() {
    let mut view = read_payload(
        "post",
        r#"{"content_v2":[[{"tag":"text","text":"@_user_1 第一段"}],[{"tag":"md","text":"    缩进代码"}]]}"#,
    );
    let mentions = vec![Mention {
        key: Some("@_user_1".into()),
        id: Some(MentionId {
            open_id: Some("ou_li".into()),
        }),
        name: Some("李明".into()),
    }];
    view.strip_mentions(&mentions, "ou_bot");
    assert_eq!(view.body(), "@李明 第一段\n    缩进代码");
}

/// A plain `text` body survives mention cleanup verbatim, edges included: the
/// reader, not the stripper, decides what a body's whitespace means.
#[test]
fn a_text_message_keeps_its_surrounding_spaces() {
    let mut view = read_payload("text", r#"{"text":"  @_user_1 你好  "}"#);
    let mentions = vec![Mention {
        key: Some("@_user_1".into()),
        id: Some(MentionId {
            open_id: Some("ou_li".into()),
        }),
        name: Some("李明".into()),
    }];
    view.strip_mentions(&mentions, "ou_bot");
    assert_eq!(view.body(), "  @李明 你好  ");
}

/// An inline wrapper with an empty `content_v2` and a top-level `files[]`
/// entry reads as its file marker alone — no leading blank line (the
/// pre-batch reader's output).
#[test]
fn an_empty_inline_wrapper_with_files_has_no_leading_blank_line() {
    let view = read_payload(
        "interactive",
        r#"{"content_v2":[],"files":[{"file_key":"fk_a","file_name":"a.txt","is_folder":false}]}"#,
    );
    assert_eq!(view.origin, Origin::InlineCard);
    assert_eq!(view.body(), "[文件: a.txt]");
}

/// ADR-0131 §7: a quote's own reads must finish inside the outer race, so the
/// renderer's budget is strictly smaller.
#[test]
fn the_quote_inner_budget_is_below_the_total() {
    assert!(QUOTE_INNER_BUDGET < QUOTE_TOTAL_BUDGET);
}

/// §B/§7: the direct path has no text cap (the platform's body is the bound),
/// while a quote caps a non-forward parent at [`QUOTE_TEXT_CAP`].
#[test]
fn direct_keeps_text_past_the_quote_cap() {
    let long = "很".repeat(QUOTE_TEXT_CAP + 1);
    let view = read_payload("text", &json!({ "text": long }).to_string());
    assert_eq!(
        render(&view, Path::Direct).text.chars().count(),
        QUOTE_TEXT_CAP + 1
    );
    let quoted = render(&view, Path::Quoted).text;
    assert_eq!(
        quoted.chars().count(),
        "[引用消息]:\n".chars().count() + QUOTE_TEXT_CAP
    );
}

/// ADR-0131 §6: a parent that contributes nothing gets no quote header and no
/// refs. A `system` notice takes the earlier `Origin::Ignored` guard; an empty
/// text body reaches the same outcome through the quoted-body guard.
#[test]
fn an_empty_body_quote_renders_nothing() {
    let view = read_payload("text", r#"{"text":""}"#);
    assert_eq!(render(&view, Path::Direct).text, "");
    let quoted = render(&view, Path::Quoted);
    assert_eq!(quoted.text, "");
    assert!(quoted.images.is_empty());
    assert!(quoted.files.is_empty());

    let system = read_payload("system", r#"{"content":"{}"}"#);
    assert_eq!(render(&system, Path::Quoted).text, "");
}

/// §4.1/§4.3: a quote's 2000-character cap must not cut a generated
/// `code_block` fence open. The closer lands before the cap, so the caller's
/// `\n\n` and the reply are never swallowed into the block.
#[test]
fn a_quoted_code_block_closes_at_the_quote_cap() {
    use crate::feishu::card::sanitize::{closes_fence, opens_fence};

    let code = "x".repeat(QUOTE_TEXT_CAP + 500);
    let view = read_payload(
        "post",
        &json!({ "content_v2": [[{ "tag": "code_block", "language": "rust", "text": code }]] }).to_string(),
    );
    let rendered = render(&view, Path::Quoted);
    let quoted = rendered
        .text
        .strip_prefix("[引用消息]:\n")
        .expect("the quote carries its path prefix");
    assert!(
        quoted.chars().count() <= QUOTE_TEXT_CAP,
        "the body stays within the cap: {}",
        quoted.chars().count()
    );
    let mut open = None;
    for line in quoted.lines() {
        match open {
            Some(run) if closes_fence(line, run) => open = None,
            Some(_) => {}
            None => {
                if let Some(run) = opens_fence(line)
                    && !closes_fence(line, run)
                {
                    open = Some(run);
                }
            }
        }
    }
    assert!(open.is_none(), "the quoted cut closes the fence: {quoted}");
    assert!(quoted.ends_with("```"), "the closer is present: {quoted}");
}

/// §4.4 (#1360): a reply whose parent is another row of the same fetched set
/// carries one compact marker line before its body — the parent's stamp through
/// the rows' `format_time`, the parent's roster label, and the parent's first
/// rendered line. The parent's own row is unchanged.
#[tokio::test]
async fn forward_reply_marker_present() {
    let platform = Arc::new(crate::bridge::test_support::RecordingPlatform::new());
    let feishu: Arc<dyn Platform> = platform;
    let items = vec![
        fetched("om_root", None, "merge_forward", "{}"),
        fetched(
            "om_a",
            Some("om_root"),
            "text",
            r#"{"text":"现在 GitHub Copilot 支持最新的 6.3 Astra 了吗？"}"#,
        ),
        reply_fetched("om_b", Some("om_root"), "om_a", r#"{"text":"是的，支持了"}"#),
    ];
    let rendered = transcript(
        &render_forward(
            &feishu,
            "om_root",
            &items,
            tokio::time::Instant::now() + std::time::Duration::from_secs(1),
            |_| STAMP.to_string(),
        )
        .await
        .expect("the transcript renders"),
    );
    assert_eq!(
        rendered,
        concat!(
            "[合并转发]\n",
            "[01-02 03:04] 成员 1: 现在 GitHub Copilot 支持最新的 6.3 Astra 了吗？\n",
            "[01-02 03:04] 成员 1: ↪ 回复 [01-02 03:04] 成员 1: 现在 GitHub Copilot 支持最新的 6.3 Astra 了吗？\n",
            "  是的，支持了\n",
            "（共 2 条）",
        )
    );
}

/// §4.4 (#1360): a parent outside the fetched set emits no marker — the reply
/// body still renders — and there is no extra read to find it: the mock's call
/// counts are the same as a plain transcript's.
#[tokio::test]
async fn forward_reply_marker_absent_for_a_parent_outside_the_set() {
    let platform = Arc::new(crate::bridge::test_support::RecordingPlatform::new());
    let feishu: Arc<dyn Platform> = platform.clone();
    let items = vec![
        fetched("om_root", None, "merge_forward", "{}"),
        reply_fetched("om_b", Some("om_root"), "om_missing", r#"{"text":"收到"}"#),
    ];
    let rendered = transcript(
        &render_forward(
            &feishu,
            "om_root",
            &items,
            tokio::time::Instant::now() + std::time::Duration::from_secs(1),
            |_| STAMP.to_string(),
        )
        .await
        .expect("the transcript renders"),
    );
    assert_eq!(rendered, "[合并转发]\n[01-02 03:04] 成员 1: 收到\n（共 1 条）");
    assert_eq!(
        platform.user_name_calls.lock().unwrap().clone(),
        vec!["ou_sender".to_string()],
        "only the reply row's own sender is looked up"
    );
    assert!(platform.get_message_calls.lock().unwrap().is_empty());
}

/// The whole message-level transcript text: header, rows and footer.
fn transcript(blocks: &[Block]) -> String {
    blocks.iter().map(Block::render).collect::<Vec<_>>().join("\n")
}

fn fetched(id: &str, parent: Option<&str>, msg_type: &str, content: &str) -> FetchedItem {
    FetchedItem {
        message_id: id.into(),
        upper_message_id: parent.map(str::to_string),
        parent_id: None,
        msg_type: msg_type.into(),
        content: content.into(),
        mentions: Vec::new(),
        sender_id: Some("ou_sender".into()),
        sender_type: Some("user".into()),
        create_time: Some(0),
    }
}

/// A fetched text row that replies to `reply_to`; `parent` stays the forward
/// tree's parent.
fn reply_fetched(id: &str, parent: Option<&str>, reply_to: &str, content: &str) -> FetchedItem {
    let mut item = fetched(id, parent, "text", content);
    item.parent_id = Some(reply_to.into());
    item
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
        share: None,
    };
    assert_eq!(
        view.body(),
        "第一段\n```rust\nfn main() {}\n```\n[图片]\n---\n↪ 回复 [01-02 03:04] 李明: 上一行"
    );
}

/// §4.4: a parent with no `create_time` has no stamp, so the marker drops the
/// `[…]` group rather than emitting empty brackets.
#[test]
fn a_reply_without_a_stamp_omits_the_brackets() {
    let block = Block::Reply {
        stamp: String::new(),
        name: "成员 1".into(),
        excerpt: "上一行".into(),
    };
    assert_eq!(block.render(), "↪ 回复 成员 1: 上一行");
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
