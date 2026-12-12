//! A Feishu **Merged Forward** (`merge_forward`) rendered as a transcript for
//! the prompt (#1350). Quoting one — or receiving one directly — used to reach
//! the model as `[合并转发]`, four characters and no content, because the
//! sub-messages are absent from the event body and `get_message` kept only the
//! root row.
//!
//! One renderer serves both paths. The tree is rebuilt from
//! `upper_message_id`; each row is one `[MM-DD HH:MM] 名字: 首行` line with
//! continuation lines indented two spaces, nested forwards indented two more.
//! Attachments are text markers only — nothing inside a forward is downloaded
//! (ADR-0009 amendment): `[图片]` / `[文件: name]`.
//!
//! Every read the renderer makes is best-effort inside the caller's deadline:
//! sender names resolve in parallel (one lookup per distinct sender, 500ms
//! total), an unreadable card child gets one rendered-view read, and a failed
//! or slow read degrades to the stable `成员 N` label or the per-type
//! placeholder — never to a dropped transcript and never to an open_id.

// The module lands one commit ahead of its two callers (#1350); the wiring
// commit removes this allow together with the ones on `FetchedItem`.
#![allow(dead_code)]

use crate::feishu::Platform;
use crate::feishu::client::FetchedItem;
use crate::feishu::message::{
    CARD_VIEW_BUDGET, message_text, needs_rendered_view, rendered_card_view, strip_mentions,
};
use futures_util::future::join_all;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// The most rows a transcript carries. A forward is a prompt prefix, not the
/// turn's subject; a longer one is cut with the end marker.
const MAX_ITEMS: usize = 30;

/// The most characters the whole tree may occupy, marker included.
const MAX_CHARS: usize = 4000;

/// How many nested-forward levels are expanded (root rows are depth 0).
const MAX_DEPTH: usize = 2;

/// The total a forward's sender-name lookups may spend, in parallel. Past it
/// the stable `成员 N` labels stand.
const NAME_BUDGET: Duration = Duration::from_millis(500);

/// The fetch a caller allows a received forward's `get_message` (the quote path
/// shares [`QUOTED_SOURCE_BUDGET`](crate::feishu::message::QUOTED_SOURCE_BUDGET)).
pub(crate) const FORWARD_FETCH_BUDGET: Duration = Duration::from_millis(1500);

/// What a nested forward past [`MAX_DEPTH`] renders in place of its children.
const DEEPER: &str = "[合并转发（更深，已省略）]";

/// The end marker a cut transcript carries; `N` is the forward's whole row
/// count, so the model knows how much it is missing.
fn end_marker(total: usize) -> String {
    format!("（已截断，共 {total} 条）")
}

/// Render a forward's subtree as prompt text, or `None` when it has no rows to
/// render (the caller keeps its `[合并转发]` placeholder).
///
/// `deadline` bounds every read this makes; `format_time` turns a row's
/// `create_time` (epoch ms) into the `MM-DD HH:MM` stamp, injected so tests do
/// not depend on the machine's timezone.
pub(crate) async fn render_forward(
    feishu: &Arc<dyn Platform>,
    root_message_id: &str,
    items: &[FetchedItem],
    deadline: Instant,
    format_time: fn(i64) -> String,
) -> Option<String> {
    let (names, cards) = prefetch(feishu, root_message_id, items, deadline).await;
    render_rows(root_message_id, items, &names, &cards, format_time)
}

/// The `MM-DD HH:MM` stamp in the machine's local time — the same clock the
/// cards use. An unparseable epoch renders no stamp.
pub(crate) fn local_stamp(epoch_ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(epoch_ms)
        .map(|at| at.with_timezone(&chrono::Local).format("%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

/// Resolve sender names and card prose for the rows that need them, both while
/// the caller's deadline still holds. Name lookups run in parallel, one per
/// distinct human sender; card reads run in parallel, one per unreadable card
/// child, each capped at [`CARD_VIEW_BUDGET`].
async fn prefetch(
    feishu: &Arc<dyn Platform>,
    root: &str,
    items: &[FetchedItem],
    deadline: Instant,
) -> (HashMap<String, String>, HashMap<String, String>) {
    // First appearance decides both sets: the label order must be stable
    // across renders, and the lookups must dedupe.
    let mut seen = HashSet::new();
    let mut sender_ids = Vec::new();
    let mut card_ids = Vec::new();
    for item in items {
        if item.message_id == root {
            continue;
        }
        if item.sender_type.as_deref() != Some("app")
            && let Some(id) = item.sender_id.as_deref().filter(|id| !id.is_empty())
            && seen.insert(id)
        {
            sender_ids.push(id.to_string());
        }
        if item.msg_type == "interactive"
            && needs_rendered_view(&item.msg_type, &message_text(&item.msg_type, &item.content))
        {
            card_ids.push(item.message_id.clone());
        }
    }
    let names = resolve_names(feishu, &sender_ids, budget(deadline, NAME_BUDGET));
    let cards = resolve_cards(feishu, &card_ids, budget(deadline, CARD_VIEW_BUDGET));
    tokio::join!(names, cards)
}

/// What is left of the caller's deadline, capped at `cap`.
fn budget(deadline: Instant, cap: Duration) -> Duration {
    deadline.saturating_duration_since(Instant::now()).min(cap)
}

/// One `user_name` call per distinct sender, all in flight together. A timeout
/// or a failed lookup leaves that sender without a name; the roster then uses
/// its stable member label.
async fn resolve_names(
    feishu: &Arc<dyn Platform>,
    ids: &[String],
    slice: Duration,
) -> HashMap<String, String> {
    // A spent deadline must not issue requests whose answers are discarded.
    if ids.is_empty() || slice.is_zero() {
        return HashMap::new();
    }
    let lookups = ids.iter().map(|id| feishu.user_name(id));
    match tokio::time::timeout(slice, join_all(lookups)).await {
        Ok(results) => ids
            .iter()
            .zip(results)
            .filter_map(|(id, result)| result.ok().flatten().map(|name| (id.clone(), name)))
            .collect(),
        Err(_) => {
            tracing::debug!("forward sender-name lookups exceeded their budget");
            HashMap::new()
        }
    }
}

/// The rendered prose of every unreadable card child, read in parallel. A
/// failed or slow read leaves that child on its per-type placeholder.
async fn resolve_cards(
    feishu: &Arc<dyn Platform>,
    ids: &[String],
    slice: Duration,
) -> HashMap<String, String> {
    // A spent deadline must not issue requests whose answers are discarded.
    if ids.is_empty() || slice.is_zero() {
        return HashMap::new();
    }
    let reads = ids.iter().map(|id| rendered_card_view(feishu, id, slice));
    join_all(reads)
        .await
        .into_iter()
        .zip(ids)
        .filter_map(|(view, id)| view.and_then(|view| view.text).map(|text| (id.clone(), text)))
        .collect()
}

/// The pure half: rebuild the tree and write it under the caps. Split out so
/// the nesting, labels and truncation are decided without any I/O.
fn render_rows(
    root: &str,
    items: &[FetchedItem],
    names: &HashMap<String, String>,
    cards: &HashMap<String, String>,
    format_time: fn(i64) -> String,
) -> Option<String> {
    let children = tree(root, items);
    if children.is_empty() {
        return None;
    }
    let total = items.iter().filter(|item| item.message_id != root).count();
    let roster = Roster::new(items, names, root);
    let mut lines = Vec::new();
    let mut rendered = 0usize;
    let mut truncated = false;
    walk(
        root,
        0,
        &children,
        &roster,
        cards,
        format_time,
        &mut lines,
        &mut rendered,
        &mut truncated,
    );
    if lines.is_empty() {
        return None;
    }
    Some(assemble(lines, total, truncated))
}

/// Group rows by their parent. A row naming a parent the response did not
/// include is attached to the root rather than dropped.
fn tree<'a>(root: &'a str, items: &'a [FetchedItem]) -> HashMap<&'a str, Vec<&'a FetchedItem>> {
    let known: HashSet<&str> = items.iter().map(|item| item.message_id.as_str()).collect();
    let mut children: HashMap<&str, Vec<&FetchedItem>> = HashMap::new();
    for item in items {
        if item.message_id == root {
            continue;
        }
        let parent = item
            .upper_message_id
            .as_deref()
            .filter(|parent| *parent != root && known.contains(parent))
            .unwrap_or(root);
        children.entry(parent).or_default().push(item);
    }
    children
}

#[allow(clippy::too_many_arguments)]
fn walk(
    parent: &str,
    depth: usize,
    children: &HashMap<&str, Vec<&FetchedItem>>,
    roster: &Roster,
    cards: &HashMap<String, String>,
    format_time: fn(i64) -> String,
    lines: &mut Vec<String>,
    rendered: &mut usize,
    truncated: &mut bool,
) {
    let Some(rows) = children.get(parent) else {
        return;
    };
    let indent = "  ".repeat(depth);
    for item in rows {
        if *rendered >= MAX_ITEMS {
            *truncated = true;
            return;
        }
        let nested = item.msg_type == "merge_forward";
        let body = if nested && depth >= MAX_DEPTH {
            DEEPER.to_string()
        } else {
            item_body(item, cards)
        };
        let stamp = item.create_time.map(format_time).unwrap_or_default();
        push_lines(lines, &indent, &stamp, roster.label(item), &body);
        *rendered += 1;
        if nested && depth < MAX_DEPTH {
            walk(
                &item.message_id,
                depth + 1,
                children,
                roster,
                cards,
                format_time,
                lines,
                rendered,
                truncated,
            );
        }
    }
}

/// A row's own text: the rendered card prose when a card child was readable,
/// otherwise the payload's text with mention placeholders replaced
/// (attachments stay markers — nothing inside a forward is downloaded).
fn item_body(item: &FetchedItem, cards: &HashMap<String, String>) -> String {
    if let Some(prose) = cards.get(&item.message_id) {
        return prose.clone();
    }
    strip_mentions(&message_text(&item.msg_type, &item.content), &item.mentions, "")
}

fn push_lines(lines: &mut Vec<String>, indent: &str, stamp: &str, label: &str, body: &str) {
    let head = if stamp.is_empty() {
        String::new()
    } else {
        format!("[{stamp}] ")
    };
    let mut body_lines = body.lines();
    let first = body_lines.next().unwrap_or_default();
    lines.push(format!("{indent}{head}{label}: {first}"));
    for line in body_lines {
        lines.push(format!("{indent}  {line}"));
    }
}

/// Who said each row. A sender that resolves a name keeps it; every other human
/// sender gets a stable `成员 N` by first appearance, and an app sender reads
/// `机器人` without consuming a number. An open_id is never a label.
struct Roster {
    /// One label per rendered row, keyed by message id — the only key the
    /// writer looks rows up by, so no row can render without one.
    by_row: HashMap<String, String>,
}

impl Roster {
    fn new(items: &[FetchedItem], names: &HashMap<String, String>, root: &str) -> Self {
        let mut by_row = HashMap::new();
        let mut named: HashMap<&str, String> = HashMap::new();
        let mut next = 0usize;
        for item in items {
            // The root row is the forward container itself, never a rendered
            // line; letting it consume a number would shift every label.
            if item.message_id == root {
                continue;
            }
            let label = if item.sender_type.as_deref() == Some("app") {
                "机器人".to_string()
            } else {
                match item.sender_id.as_deref().filter(|id| !id.is_empty()) {
                    Some(id) => named
                        .entry(id)
                        .or_insert_with(|| {
                            next += 1;
                            names.get(id).cloned().unwrap_or_else(|| format!("成员 {next}"))
                        })
                        .clone(),
                    None => {
                        next += 1;
                        format!("成员 {next}")
                    }
                }
            };
            by_row.insert(item.message_id.clone(), label);
        }
        Self { by_row }
    }

    fn label(&self, item: &FetchedItem) -> &str {
        self.by_row
            .get(&item.message_id)
            .map(String::as_str)
            .expect("every rendered row carries a roster label")
    }
}

/// Join the lines under [`MAX_CHARS`]. A cut tree keeps the end marker on its
/// own line and truncates the row it stopped in with `…`.
fn assemble(lines: Vec<String>, total: usize, truncated: bool) -> String {
    let length = lines.iter().map(|line| line.chars().count()).sum::<usize>() + lines.len().saturating_sub(1);
    if !truncated && length <= MAX_CHARS {
        return lines.join("\n");
    }
    let marker = end_marker(total);
    let allowed = MAX_CHARS.saturating_sub(marker.chars().count() + 1);
    let mut out = String::new();
    let mut used = 0usize;
    for line in lines {
        let separator = usize::from(!out.is_empty());
        let line_len = line.chars().count();
        if used + separator + line_len <= allowed {
            if separator == 1 {
                out.push('\n');
            }
            out.push_str(&line);
            used += separator + line_len;
            continue;
        }
        // Stop mid-row: whatever fits of it, then `…`.
        let room = allowed.saturating_sub(used + separator + 1);
        if room > 0 {
            if separator == 1 {
                out.push('\n');
            }
            out.extend(line.chars().take(room));
            out.push('…');
        }
        break;
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(&marker);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::test_support::RecordingPlatform;
    use crate::feishu::event::{Mention, MentionId};

    fn row(id: &str, parent: Option<&str>, msg_type: &str, content: &str, sender: &str) -> FetchedItem {
        FetchedItem {
            message_id: id.into(),
            upper_message_id: parent.map(str::to_string),
            msg_type: msg_type.into(),
            content: content.into(),
            mentions: Vec::new(),
            sender_id: Some(sender.into()),
            sender_type: Some("user".into()),
            create_time: Some(0),
        }
    }

    fn text(id: &str, parent: &str, body: &str, sender: &str) -> FetchedItem {
        row(
            id,
            Some(parent),
            "text",
            &serde_json::json!({ "text": body }).to_string(),
            sender,
        )
    }

    fn stamp(_ms: i64) -> String {
        "01-02 03:04".into()
    }

    fn render(items: &[FetchedItem]) -> String {
        render_rows("om_root", items, &HashMap::new(), &HashMap::new(), stamp).expect("the forward renders")
    }

    #[test]
    fn sibling_rows_render_with_the_sender_label() {
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            text("om_a", "om_root", "第一条", "ou_a"),
        ];
        assert_eq!(render(&items), "[01-02 03:04] 成员 1: 第一条");
    }

    #[test]
    fn continuation_lines_and_deeper_nesting_indent_by_two() {
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            text("om_a", "om_root", "第一行\n第二行", "ou_a"),
            row("om_f1", Some("om_root"), "merge_forward", "{}", "ou_a"),
            text("om_b", "om_f1", "更深一层", "ou_b"),
            row("om_f2", Some("om_f1"), "merge_forward", "{}", "ou_b"),
            text("om_c", "om_f2", "第三层文本", "ou_a"),
        ];
        let rendered = render(&items);
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(lines[0], "[01-02 03:04] 成员 1: 第一行");
        assert_eq!(lines[1], "  第二行", "a continuation indents two spaces");
        assert_eq!(lines[2], "[01-02 03:04] 成员 1: [合并转发]");
        assert_eq!(lines[3], "  [01-02 03:04] 成员 2: 更深一层");
        assert_eq!(lines[4], "  [01-02 03:04] 成员 2: [合并转发]");
        assert_eq!(
            lines[5], "    [01-02 03:04] 成员 1: 第三层文本",
            "depth 2 indents twice"
        );
    }

    #[test]
    fn a_forward_past_the_depth_cap_emits_the_deeper_marker() {
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            row("om_f1", Some("om_root"), "merge_forward", "{}", "ou_a"),
            row("om_f2", Some("om_f1"), "merge_forward", "{}", "ou_a"),
            row("om_f3", Some("om_f2"), "merge_forward", "{}", "ou_a"),
            text("om_d", "om_f3", "第三层的内容", "ou_a"),
        ];
        let rendered = render(&items);
        assert!(
            rendered.contains(&format!("    [01-02 03:04] 成员 1: {DEEPER}")),
            "the depth-3 forward is marked, not expanded: {rendered}"
        );
        assert!(
            !rendered.contains("第三层的内容"),
            "a row past the depth cap never reaches the prompt: {rendered}"
        );
    }

    #[test]
    fn the_thirty_first_row_is_dropped_with_the_end_marker() {
        let mut items = vec![row("om_root", None, "merge_forward", "{}", "ou_root")];
        for n in 0..32 {
            items.push(text(&format!("om_{n}"), "om_root", "一条", "ou_a"));
        }
        let rendered = render(&items);
        assert_eq!(
            rendered.lines().filter(|line| line.contains("一条")).count(),
            MAX_ITEMS
        );
        assert!(
            rendered.ends_with("（已截断，共 32 条）"),
            "the marker counts the whole forward: {rendered}"
        );
    }

    #[test]
    fn an_over_budget_tree_truncates_mid_row_and_stays_under_the_cap() {
        let mut items = vec![row("om_root", None, "merge_forward", "{}", "ou_root")];
        for n in 0..3 {
            items.push(text(
                &format!("om_{n}"),
                "om_root",
                &"很长的内容".repeat(300),
                "ou_a",
            ));
        }
        let rendered = render(&items);
        assert!(rendered.chars().count() <= MAX_CHARS, "cap holds");
        assert!(rendered.contains('…'), "the cut row is marked: {rendered}");
        assert!(rendered.ends_with("（已截断，共 3 条）"));
    }

    #[test]
    fn two_senders_get_member_labels_and_an_app_sender_is_the_bot() {
        let mut app = text("om_app", "om_root", "机器人说的", "cli_bot");
        app.sender_type = Some("app".into());
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            text("om_a", "om_root", "甲", "ou_a"),
            text("om_b", "om_root", "乙", "ou_b"),
            app,
        ];
        let rendered = render(&items);
        assert_eq!(
            rendered.lines().collect::<Vec<_>>(),
            vec![
                "[01-02 03:04] 成员 1: 甲",
                "[01-02 03:04] 成员 2: 乙",
                "[01-02 03:04] 机器人: 机器人说的",
            ]
        );
    }

    #[test]
    fn a_resolved_name_wins_and_an_unresolved_sender_keeps_its_index() {
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            text("om_a", "om_root", "甲", "ou_a"),
            text("om_b", "om_root", "乙", "ou_b"),
        ];
        let names = HashMap::from([("ou_a".to_string(), "李明".to_string())]);
        let rendered = render_rows("om_root", &items, &names, &HashMap::new(), stamp).unwrap();
        assert_eq!(
            rendered.lines().collect::<Vec<_>>(),
            vec!["[01-02 03:04] 李明: 甲", "[01-02 03:04] 成员 2: 乙"],
            "an unresolvable sender falls back to its stable member index"
        );
    }

    #[test]
    fn mention_tokens_become_names_and_attachment_rows_stay_markers() {
        let mut with_mention = text("om_a", "om_root", "@_user_1 看这个", "ou_a");
        with_mention.mentions = vec![Mention {
            key: Some("@_user_1".into()),
            id: Some(MentionId {
                open_id: Some("ou_b".into()),
            }),
            name: Some("李明".into()),
        }];
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            with_mention,
            row(
                "om_img",
                Some("om_root"),
                "image",
                r#"{"image_key":"img_1"}"#,
                "ou_b",
            ),
            row(
                "om_file",
                Some("om_root"),
                "file",
                r#"{"file_key":"fk_1","file_name":"a.pdf"}"#,
                "ou_b",
            ),
        ];
        let rendered = render(&items);
        assert!(rendered.contains("成员 1: @李明 看这个"));
        assert!(rendered.contains("成员 2: [图片]"));
        assert!(rendered.contains("成员 2: [文件: a.pdf]"));
    }

    #[tokio::test]
    async fn each_sender_is_looked_up_once_and_its_name_is_used() {
        let mut platform = RecordingPlatform::new();
        platform.user_names.insert("ou_a".into(), "李明".into());
        let platform = Arc::new(platform);
        let feishu: Arc<dyn Platform> = platform.clone();
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            text("om_a", "om_root", "甲", "ou_a"),
            text("om_b", "om_root", "乙", "ou_a"),
            text("om_c", "om_root", "丙", "ou_b"),
        ];
        let rendered = render_forward(
            &feishu,
            "om_root",
            &items,
            Instant::now() + Duration::from_secs(2),
            stamp,
        )
        .await
        .expect("renders");
        assert_eq!(
            platform.user_name_calls.lock().unwrap().clone(),
            vec!["ou_a".to_string(), "ou_b".to_string()],
            "one lookup per distinct sender, in first-appearance order"
        );
        assert!(rendered.contains("李明: 甲"));
        assert!(rendered.contains("李明: 乙"));
        assert!(rendered.contains("成员 2: 丙"));
    }

    /// A hanging name lookup never costs the transcript: the 500ms cap expires
    /// and the stable member labels stand.
    #[tokio::test]
    async fn a_hanging_name_lookup_still_renders_the_transcript() {
        let platform = Arc::new(RecordingPlatform::new());
        *platform.user_name_delay.lock().unwrap() = Some(Duration::from_secs(10));
        let feishu: Arc<dyn Platform> = platform.clone();
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            text("om_a", "om_root", "甲", "ou_a"),
        ];
        let started = std::time::Instant::now();
        let rendered = render_forward(
            &feishu,
            "om_root",
            &items,
            Instant::now() + Duration::from_secs(2),
            stamp,
        )
        .await
        .expect("renders");
        assert!(rendered.contains("成员 1: 甲"), "{rendered}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the name budget, not the deadline, ended the lookup"
        );
    }

    /// A card child's raw form is unreadable; its rendered view supplies the
    /// prose (#1302's reader, reused here).
    #[tokio::test]
    async fn a_card_child_renders_its_rendered_view() {
        let platform = Arc::new(RecordingPlatform::new());
        platform.given_card_view(
            "om_card",
            serde_json::json!({
                "schema": "2.0",
                "body": { "elements": [
                    { "tag": "markdown", "content": "卡片正文" }
                ] }
            }),
        );
        let feishu: Arc<dyn Platform> = platform.clone();
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            row(
                "om_card",
                Some("om_root"),
                "interactive",
                r#"{"json_card":"{\"schema\":\"2.0\",\"body\":{\"elements\":[]}}"}"#,
                "ou_a",
            ),
        ];
        let rendered = render_forward(
            &feishu,
            "om_root",
            &items,
            Instant::now() + Duration::from_secs(2),
            stamp,
        )
        .await
        .expect("renders");
        assert!(rendered.contains("成员 1: 卡片正文"), "{rendered}");
        assert_eq!(
            platform.card_view_reads.lock().unwrap().clone(),
            vec!["om_card".to_string()]
        );
    }

    #[test]
    fn a_row_whose_parent_is_missing_attaches_to_the_root() {
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            text("om_orphan", "om_missing", "孤儿", "ou_a"),
        ];
        assert_eq!(
            render(&items),
            "[01-02 03:04] 成员 1: 孤儿",
            "a row naming a parent the response omitted is kept, not dropped"
        );
    }

    #[test]
    fn a_forward_with_no_rows_degrades_to_none() {
        let items = vec![row("om_root", None, "merge_forward", "{}", "ou_root")];
        assert!(render_rows("om_root", &items, &HashMap::new(), &HashMap::new(), stamp).is_none());
    }
}
