//! A Feishu **Merged Forward** (`merge_forward`) rendered as a transcript for
//! the prompt (#1350). Quoting one — or receiving one directly — used to reach
//! the model as `[合并转发]`, four characters and no content, because the
//! sub-messages are absent from the event body and `get_message` kept only the
//! root row.
//!
//! One renderer serves both paths. The tree is rebuilt from
//! `upper_message_id`; each row is one `[MM-DD HH:MM] 名字: 首行` line with
//! continuation lines indented two spaces, nested forwards indented two more.
//! A message-level transcript opens with `[合并转发]` and ends with `（共 N 条）`
//! (or `（已截断，共 N 条）`); a nested forward rendered as a row keeps only its
//! marker line (ADR-0131 §4.5).
//! Attachments are text markers only — nothing inside a forward is downloaded
//! (ADR-0009 amendment): `[图片]` / `[文件: name]`.
//!
//! Every read the renderer makes is best-effort inside the caller's deadline:
//! sender and share-target names resolve in parallel (one lookup per distinct
//! id, 500ms total), an unreadable card child gets one rendered-view read, and
//! a failed or slow read degrades to the stable `成员 N` label, the bare
//! `[分享]`, or the per-type placeholder — never to a dropped transcript and
//! never to an open_id/chat_id.

use crate::feishu::Platform;
use crate::feishu::card::sanitize::{closes_fence, opens_fence};
use crate::feishu::client::FetchedItem;
use crate::feishu::inbound::{
    self, Block, FORWARD_TEXT_CAP, InboundView, MessageKind, NAME_LOOKUP_BUDGET, Origin, Path, ShareTarget,
    read_payload,
};
use futures_util::future::join_all;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// The most rows a transcript carries. A forward is a prompt prefix, not the
/// turn's subject; a longer one is cut with the end marker.
const FORWARD_MAX_ITEMS: usize = 30;

/// How many nested-forward levels are expanded (root rows are depth 0).
const FORWARD_MAX_DEPTH: usize = 2;

/// What a nested forward past [`FORWARD_MAX_DEPTH`] renders in place of its
/// children.
const DEEPER: &str = "[合并转发（更深，已省略）]";

/// What a message-level forward opens with (ADR-0131 §4.5). A nested forward
/// rendered as a row keeps only its `read_payload` marker and never this
/// message-level header/footer.
const FORWARD_HEADER: &str = "[合并转发]";

/// The end marker a cut transcript carries; `N` is the forward's whole row
/// count, so the model knows how much it is missing.
fn end_marker(total: usize) -> String {
    format!("（已截断，共 {total} 条）")
}

/// The footer a complete transcript carries (ADR-0131 §4.5).
fn count_marker(total: usize) -> String {
    format!("（共 {total} 条）")
}

/// Render a message-level forward's subtree as prompt blocks, or `None` when
/// it has no rows to render (the caller keeps its `[合并转发]` placeholder).
///
/// A successful tree is the header marker, one prose block of rows, and the
/// count footer; an empty or failed tree returns `None`, so no header/footer is
/// added (ADR-0131 §4.5). The whole text, header and footer included, stays
/// within [`FORWARD_TEXT_CAP`].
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
) -> Option<Vec<Block>> {
    let views = read_rows(items);
    let (names, cards, shares) = prefetch(feishu, root_message_id, items, &views, deadline).await;
    render_message(
        root_message_id,
        items,
        &views,
        &names,
        &cards,
        &shares,
        format_time,
    )
}

/// Read every fetched row exactly once (ADR-0131 §1). The whole forward
/// pipeline — prefetch, the total, the roster and row rendering — consults this
/// map; no later stage re-parses a payload.
fn read_rows(items: &[FetchedItem]) -> HashMap<String, InboundView> {
    items
        .iter()
        .map(|item| {
            (
                item.message_id.clone(),
                read_payload(&item.msg_type, &item.content),
            )
        })
        .collect()
}

/// The `MM-DD HH:MM` stamp in the machine's local time — the same clock the
/// cards use. An unparseable epoch renders no stamp.
pub(crate) fn local_stamp(epoch_ms: i64) -> String {
    jiff::Timestamp::from_millisecond(epoch_ms)
        .ok()
        .map(|at| {
            at.to_zoned_datetime(jiff::tz::TimeZone::system())
                .strftime("%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

/// Resolve sender names, share names and card prose for the rows that need
/// them, all while the caller's deadline still holds. Name lookups run in
/// parallel, one per distinct human sender and one per distinct share target;
/// card reads run in parallel, one per unreadable card child, each capped at
/// [`CARD_VIEW_BUDGET`](crate::feishu::inbound::CARD_VIEW_BUDGET).
async fn prefetch(
    feishu: &Arc<dyn Platform>,
    root: &str,
    items: &[FetchedItem],
    views: &HashMap<String, InboundView>,
    deadline: Instant,
) -> (
    HashMap<String, String>,
    HashMap<String, String>,
    HashMap<ShareTarget, String>,
) {
    // First appearance decides every set: the label order must be stable
    // across renders, and the lookups must dedupe.
    let mut seen = HashSet::new();
    let mut sender_ids = Vec::new();
    let mut share_targets = HashSet::new();
    let mut shares = Vec::new();
    let mut card_items = Vec::new();
    for item in items {
        if item.message_id == root {
            continue;
        }
        let view = views
            .get(&item.message_id)
            .expect("every fetched row was read once");
        // A notice is never delivered (ADR-0131 §3): it consumes no name
        // lookup, no row and no roster number.
        if view.origin == Origin::Ignored {
            continue;
        }
        if item.sender_type.as_deref() != Some("app")
            && let Some(id) = item.sender_id.as_deref().filter(|id| !id.is_empty())
            && seen.insert(id)
        {
            sender_ids.push(id.to_string());
        }
        if let Some(target) = view.share.clone()
            && share_targets.insert(target.clone())
        {
            shares.push(target);
        }
        if view.wants_card_view() {
            card_items.push(item);
        }
    }
    let slice = budget(deadline, NAME_LOOKUP_BUDGET);
    let names = resolve_names(feishu, &sender_ids, slice);
    let shares = resolve_shares(feishu, &shares, slice);
    let cards = resolve_cards(feishu, &card_items, views, deadline);
    tokio::join!(names, cards, shares)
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

/// One chat/user lookup per distinct share target, all in flight together. A
/// timeout or a failed lookup leaves that share on its bare `[分享]`; the id
/// never reaches the prompt either way (#1366).
async fn resolve_shares(
    feishu: &Arc<dyn Platform>,
    targets: &[ShareTarget],
    slice: Duration,
) -> HashMap<ShareTarget, String> {
    // A spent deadline must not issue requests whose answers are discarded.
    if targets.is_empty() || slice.is_zero() {
        return HashMap::new();
    }
    let lookups = targets.iter().map(|target| async move {
        match target {
            ShareTarget::Chat(id) => feishu.chat_name(id).await,
            ShareTarget::User(id) => feishu.user_name(id).await,
        }
    });
    match tokio::time::timeout(slice, join_all(lookups)).await {
        Ok(results) => targets
            .iter()
            .cloned()
            .zip(results)
            .filter_map(|(target, result)| result.ok().flatten().map(|name| (target, name)))
            .collect(),
        Err(_) => {
            tracing::debug!("forward share-name lookups exceeded their budget");
            HashMap::new()
        }
    }
}

/// The rendered prose of every unreadable card child, read in parallel through
/// [`inbound::hydrate_card`](crate::feishu::inbound::hydrate_card). A failed or
/// slow read leaves that child on its per-type placeholder.
async fn resolve_cards(
    feishu: &Arc<dyn Platform>,
    items: &[&FetchedItem],
    views: &HashMap<String, InboundView>,
    deadline: Instant,
) -> HashMap<String, String> {
    // A spent deadline must not issue requests whose answers are discarded.
    if items.is_empty() || deadline <= Instant::now() {
        return HashMap::new();
    }
    let reads = items.iter().map(|item| async move {
        let mut view = views
            .get(&item.message_id)
            .cloned()
            .expect("every fetched row was read once");
        inbound::hydrate_card(feishu, &mut view, &item.message_id, deadline).await;
        (item.message_id.clone(), view.body())
    });
    join_all(reads).await.into_iter().collect()
}

/// The rows a message-level forward renders, before its header and footer.
struct Rows {
    lines: Vec<String>,
    total: usize,
    truncated: bool,
}

/// The pure row writer: rebuild the tree and write it under the row/char caps.
/// Split out so nesting, labels and truncation are decided without any I/O;
/// [`render_message`] adds the message-level header and footer.
fn render_rows(
    root: &str,
    items: &[FetchedItem],
    views: &HashMap<String, InboundView>,
    names: &HashMap<String, String>,
    cards: &HashMap<String, String>,
    shares: &HashMap<ShareTarget, String>,
    format_time: fn(i64) -> String,
) -> Option<Rows> {
    let children = tree(root, items);
    if children.is_empty() {
        return None;
    }
    let total = items
        .iter()
        .filter(|item| {
            item.message_id != root
                && views
                    .get(&item.message_id)
                    .is_some_and(|view| view.origin != Origin::Ignored)
        })
        .count();
    let roster = Roster::new(items, views, names, root);
    let by_id: HashMap<&str, &FetchedItem> = items
        .iter()
        .map(|item| (item.message_id.as_str(), item))
        .collect();
    let mut writer = Writer {
        children: &children,
        root,
        items: &by_id,
        views,
        roster: &roster,
        cards,
        shares,
        format_time,
        lines: Vec::new(),
        rendered: 0,
        truncated: false,
    };
    writer.walk(root, 0);
    if writer.lines.is_empty() {
        return None;
    }
    Some(Rows {
        lines: writer.lines,
        total,
        truncated: writer.truncated,
    })
}

/// The message-level render (ADR-0131 §4.5): `[合并转发]` as a marker block,
/// the rows as one prose block, and the count footer as a marker block. The
/// whole text — header, rows and footer — stays within [`FORWARD_TEXT_CAP`],
/// and the footer is never cut: the row budget is what shrinks.
fn render_message(
    root: &str,
    items: &[FetchedItem],
    views: &HashMap<String, InboundView>,
    names: &HashMap<String, String>,
    cards: &HashMap<String, String>,
    shares: &HashMap<ShareTarget, String>,
    format_time: fn(i64) -> String,
) -> Option<Vec<Block>> {
    let rows = render_rows(root, items, views, names, cards, shares, format_time)?;
    let header = FORWARD_HEADER.chars().count();
    let plain_footer = count_marker(rows.total);
    // Two separators: header\nrows\nfooter.
    let fixed = header + 2;
    let plain_budget = FORWARD_TEXT_CAP.saturating_sub(fixed + plain_footer.chars().count());
    // Assemble against the plain footer first: only the pass itself knows
    // whether a row or a closer was dropped. A cut re-assembles once with the
    // longer cut footer, whose budget is correspondingly smaller.
    let plain = assemble(&rows.lines, plain_budget);
    let (assembled, footer) = if rows.truncated || plain.cut {
        let footer = end_marker(rows.total);
        let budget = FORWARD_TEXT_CAP.saturating_sub(fixed + footer.chars().count());
        (assemble(&rows.lines, budget), footer)
    } else {
        (plain, plain_footer)
    };
    Some(vec![
        Block::Marker(FORWARD_HEADER.to_string()),
        Block::Prose(assembled.text),
        Block::Marker(footer),
    ])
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

/// The tree writer: one cursor over the children map, the label/card lookups
/// and the caps that stop it.
struct Writer<'a> {
    children: &'a HashMap<&'a str, Vec<&'a FetchedItem>>,
    root: &'a str,
    /// Every fetched row by id: the reply marker's parent is looked up here,
    /// inside the response, never with another read (#1360).
    items: &'a HashMap<&'a str, &'a FetchedItem>,
    /// Each row's payload, read once for the whole render (ADR-0131 §1).
    views: &'a HashMap<String, InboundView>,
    roster: &'a Roster,
    cards: &'a HashMap<String, String>,
    /// Resolved share names by target: a share row's marker takes its name
    /// here, and a failed lookup keeps the bare `[分享]` (#1366).
    shares: &'a HashMap<ShareTarget, String>,
    format_time: fn(i64) -> String,
    lines: Vec<String>,
    rendered: usize,
    truncated: bool,
}

impl Writer<'_> {
    fn walk(&mut self, parent: &str, depth: usize) {
        let Some(rows) = self.children.get(parent) else {
            return;
        };
        let indent = "  ".repeat(depth);
        for item in rows {
            // A notice is not user content: it is classified before the cap,
            // so it neither consumes a slot nor marks the tree truncated
            // (ADR-0131 §3, §4.5).
            if self
                .views
                .get(&item.message_id)
                .is_some_and(|view| view.origin == Origin::Ignored)
            {
                continue;
            }
            if self.rendered >= FORWARD_MAX_ITEMS {
                self.truncated = true;
                return;
            }
            let mut view = self.row_view(item);
            if let Some(reply) = self.reply_block(item) {
                view.blocks.insert(0, reply);
            }
            let body = self.render_body(&view, depth);
            let stamp = item.create_time.map(self.format_time).unwrap_or_default();
            push_lines(&mut self.lines, &indent, &stamp, self.roster.label(item), &body);
            self.rendered += 1;
            if view.kind == MessageKind::MergeForward && depth < FORWARD_MAX_DEPTH {
                self.walk(&item.message_id, depth + 1);
            }
        }
    }

    /// A row's payload view, cloned before the card prose, share name and
    /// mention names are folded in so the stored one stays untouched —
    /// everything its own line shows except the reply marker.
    fn row_view(&self, item: &FetchedItem) -> InboundView {
        let mut view = self
            .views
            .get(&item.message_id)
            .cloned()
            .expect("every fetched row was read once");
        if let Some(prose) = self.cards.get(&item.message_id) {
            view.blocks = vec![Block::Prose(prose.clone())];
        }
        if let Some(name) = view.share.as_ref().and_then(|target| self.shares.get(target)) {
            view.apply_share_name(Some(name));
        }
        view.strip_mentions(&item.mentions, "");
        view
    }

    fn render_body(&self, view: &InboundView, depth: usize) -> String {
        if view.kind == MessageKind::MergeForward && depth >= FORWARD_MAX_DEPTH {
            DEEPER.to_string()
        } else {
            inbound::render(view, Path::ForwardRow).text
        }
    }

    /// A row's content without its reply marker — the excerpt source, so a
    /// reply to a reply stays one level (ADR-0009's depth-1 scope).
    fn content_body(&self, item: &FetchedItem, depth: usize) -> String {
        self.render_body(&self.row_view(item), depth)
    }

    /// §4.4's marker, emitted only when the row's `parent_id` names another
    /// row of this fetched tree. A missing row, the container root, or an
    /// `Ignored` notice (which has no roster label) emits nothing — and every
    /// case costs no read: the parent is right here in `items`.
    fn reply_block(&self, item: &FetchedItem) -> Option<Block> {
        let parent_id = item.parent_id.as_deref()?;
        if parent_id == self.root {
            return None;
        }
        let parent = *self.items.get(parent_id)?;
        let name = self.roster.label_of(parent_id)?;
        let excerpt = self
            .content_body(parent, self.depth_of(parent_id))
            .lines()
            .next()
            .unwrap_or_default()
            .to_string();
        Some(Block::Reply {
            stamp: parent.create_time.map(self.format_time).unwrap_or_default(),
            name: name.to_string(),
            excerpt,
        })
    }

    /// How deep a row renders: the nested forwards between it and the root,
    /// with a root child at depth 0. A row whose `upper_message_id` the response
    /// omitted attaches to the root, exactly as [`tree`] places it.
    fn depth_of(&self, id: &str) -> usize {
        let mut depth = 0;
        let mut current = id;
        let mut seen = HashSet::new();
        while seen.insert(current) {
            let Some(item) = self.items.get(current) else {
                break;
            };
            let Some(parent) = item.upper_message_id.as_deref() else {
                break;
            };
            if parent == self.root || !self.items.contains_key(parent) {
                break;
            }
            depth += 1;
            current = parent;
        }
        depth
    }
}

/// Write one row: `[stamp] label: 首行`, continuation lines indented two spaces
/// per depth. A fenced block inside the body is hoisted to column 0 and the
/// continuation indent resumes after it (ADR-0131 §4.3).
pub(crate) fn push_lines(lines: &mut Vec<String>, indent: &str, stamp: &str, label: &str, body: &str) {
    let head = if stamp.is_empty() {
        String::new()
    } else {
        format!("[{stamp}] ")
    };
    let mut body_lines = body.lines();
    let first = body_lines.next().unwrap_or_default();
    // A fence on the body's first line cannot sit after the label and still
    // parse, so the header stands alone and the opener starts at column 0.
    let mut fence = opens_fence(first);
    if fence.is_some() {
        lines.push(format!("{indent}{head}{label}:"));
        lines.push(first.to_string());
    } else {
        lines.push(format!("{indent}{head}{label}: {first}"));
    }
    for line in body_lines {
        match fence {
            // Inside a fence: opener, content and closer are hoisted to column
            // 0, or the row's indent would render them as an indented code
            // block (ADR-0131 §4.3).
            Some(open) => {
                lines.push(line.to_string());
                if closes_fence(line, open) {
                    fence = None;
                }
            }
            None => match opens_fence(line) {
                Some(open) => {
                    lines.push(line.to_string());
                    fence = Some(open);
                }
                None => lines.push(format!("{indent}  {line}")),
            },
        }
    }
    // A row is a unit: close whatever fence its own body left open before the
    // next row starts, so the following `[stamp] 名字:` line is never read as
    // code. The opener was hoisted to column 0, so the closer is too.
    if let Some(open) = fence {
        lines.push("`".repeat(open));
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
    fn new(
        items: &[FetchedItem],
        views: &HashMap<String, InboundView>,
        names: &HashMap<String, String>,
        root: &str,
    ) -> Self {
        let mut by_row = HashMap::new();
        let mut named: HashMap<&str, String> = HashMap::new();
        let mut next = 0usize;
        for item in items {
            // The root row is the forward container itself, never a rendered
            // line; letting it consume a number would shift every label.
            if item.message_id == root {
                continue;
            }
            // A notice emits no row and consumes no number (ADR-0131 §3).
            if views
                .get(&item.message_id)
                .is_some_and(|view| view.origin == Origin::Ignored)
            {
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

    /// The label of a row by id, but only for a row that emits a line: the root
    /// container and an `Ignored` notice have none (ADR-0131 §3, §4.4).
    fn label_of(&self, id: &str) -> Option<&str> {
        self.by_row.get(id).map(String::as_str)
    }
}

/// What the row assembler produced: the fence-balanced text and whether it
/// dropped a line.
struct Assembled {
    text: String,
    /// A line or part of one was dropped (`…`, a mid-fence close, or an opener
    /// that never fit), so a plain footer would be misleading.
    cut: bool,
}

/// The room a synthetic fence closer may need after the text so far: the
/// separator newline, the opener's backtick run, and (on a mid-fence cut) a
/// newline plus `…`. Emission always reserves it; the final close may spend
/// less. The reserve and the cut's fit check share this expression so they
/// cannot drift at the exact boundary.
fn closer_room(run: usize) -> usize {
    run + 3
}

/// Join the rows under `budget`, the caller having already reserved the header
/// and footer inside [`FORWARD_TEXT_CAP`]. Whatever path the cut takes — a
/// row-cap cut, a reserve trip, or a mid-row/mid-fence budget cut — the rows
/// never end inside an open fenced block: outside a fence the cut stops
/// mid-row with `…`, inside one it closes the opener's run first, and a row
/// that leaves its own fence open is closed before returning
/// (ADR-0131 §4.1, §4.3). The returned state tells the caller what happened.
fn assemble(lines: &[String], budget: usize) -> Assembled {
    let mut out = String::new();
    let mut used = 0usize;
    let mut open: Option<usize> = None;
    let mut cut = false;
    for line in lines {
        let separator = usize::from(!out.is_empty());
        let closes = open.is_some_and(|run| closes_fence(line, run));
        // An opener we emit must keep room for the synthetic closer and cut
        // mark; a line already inside a fence reserves the same room.
        let opening = match open {
            None => opens_fence(line).filter(|run| !closes_fence(line, *run)),
            Some(_) => None,
        };
        let reserve = match (open, closes) {
            (Some(run), false) => closer_room(run),
            (None, _) if opening.is_some() => closer_room(opening.unwrap_or_default()),
            _ => 0,
        };
        let line_len = line.chars().count();
        if used + separator + line_len + reserve <= budget {
            if separator == 1 {
                out.push('\n');
            }
            out.push_str(line);
            used += separator + line_len;
            if closes {
                open = None;
            } else if let Some(run) = opening {
                open = Some(run);
            }
            continue;
        }
        let Some(run) = open else {
            // Never emit half an opener: stop at the line boundary instead.
            if opening.is_some() {
                cut = true;
                break;
            }
            // Outside a fence, stop mid-row with the cut mark.
            let room = budget.saturating_sub(used + separator + 1);
            if room > 0 {
                if separator == 1 {
                    out.push('\n');
                }
                out.extend(line.chars().take(room));
                out.push('…');
            }
            cut = true;
            break;
        };
        // Inside a fence, close the opener's run before the cut mark.
        if used + closer_room(run) <= budget {
            if separator == 1 {
                out.push('\n');
            }
            out.push_str(&"`".repeat(run));
            out.push('\n');
            out.push('…');
            open = None;
        }
        cut = true;
        break;
    }
    // A row whose own body left a fence open still gets a closer, so the
    // footer can never be read as code. The emission reserve keeps room for
    // this on every path above.
    if let Some(run) = open {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&"`".repeat(run));
    }
    Assembled { text: out, cut }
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
            parent_id: None,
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

    fn reply(id: &str, parent: &str, body: &str, sender: &str, reply_to: &str) -> FetchedItem {
        let mut item = text(id, parent, body, sender);
        item.parent_id = Some(reply_to.into());
        item
    }

    /// A post row whose `md` body opens a fence and never closes it.
    fn open_fenced_post(id: &str, parent: &str, sender: &str) -> FetchedItem {
        row(
            id,
            Some(parent),
            "post",
            &serde_json::json!({ "content": [[{ "tag": "md", "text": "```\ncode" }]] }).to_string(),
            sender,
        )
    }

    fn stamp(_ms: i64) -> String {
        "01-02 03:04".into()
    }

    fn render(items: &[FetchedItem]) -> String {
        render_rows(
            "om_root",
            items,
            &read_rows(items),
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            stamp,
        )
        .expect("the forward renders")
        .lines
        .join("\n")
    }

    /// The whole message-level text: header, rows and footer.
    fn message(items: &[FetchedItem]) -> String {
        blocks_text(
            &render_message(
                "om_root",
                items,
                &read_rows(items),
                &HashMap::new(),
                &HashMap::new(),
                &HashMap::new(),
                stamp,
            )
            .expect("the forward renders"),
        )
    }

    fn blocks_text(blocks: &[Block]) -> String {
        blocks.iter().map(Block::render).collect::<Vec<_>>().join("\n")
    }

    /// The open fence after scanning the delivered lines with the same state
    /// machine the renderer uses; `None` means the text ends outside a block.
    fn open_fence_at_end(text: &str) -> Option<usize> {
        use crate::feishu::card::sanitize::{closes_fence, opens_fence};
        let mut open = None;
        for line in text.lines() {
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
        open
    }

    #[test]
    fn sibling_rows_render_with_the_sender_label() {
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            text("om_a", "om_root", "第一条", "ou_a"),
        ];
        assert_eq!(render(&items), "[01-02 03:04] 成员 1: 第一条");
    }

    /// A four-space-indented ``` inside an `md` fence is code, not a closer:
    /// the fence stays open until the real closer, and the next row and footer
    /// stay outside it (CommonMark's closing fence is indented at most three).
    #[test]
    fn an_indented_backtick_line_inside_a_fence_stays_code() {
        use crate::feishu::card::sanitize::{closes_fence, opens_fence};

        let md = "```\n    ```\ninner\n```";
        let post = serde_json::json!({ "content": [[{ "tag": "md", "text": md }]] }).to_string();
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            row("om_post", Some("om_root"), "post", &post, "ou_a"),
            text("om_next", "om_root", "后续", "ou_b"),
        ];

        let rendered = message(&items);
        let mut open = None;
        for line in rendered.lines() {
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
        assert!(open.is_none(), "the real closer ends the block: {rendered}");
        assert!(
            rendered.contains("    ```"),
            "the indented run stays code: {rendered}"
        );
        assert!(
            rendered.contains("[01-02 03:04] 成员 2: 后续"),
            "the next row is outside the fence: {rendered}"
        );
        assert!(
            rendered.ends_with("（共 2 条）"),
            "the footer is outside the fence: {rendered}"
        );
    }

    #[test]
    fn a_fenced_row_hoists_its_fence_to_column_zero() {
        // A depth-2 post child: its continuation indent is four spaces plus the
        // row's own two, which would turn a fence into an indented code block;
        // the fence's opener, content and closer are hoisted (ADR-0131 §4.3).
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            row("om_f1", Some("om_root"), "merge_forward", "{}", "ou_a"),
            row("om_f2", Some("om_f1"), "merge_forward", "{}", "ou_a"),
            row(
                "om_post",
                Some("om_f2"),
                "post",
                r#"{"content":[[{"tag":"text","text":"先看"}],[{"tag":"md","text":"```\ncode\n```"}],[{"tag":"text","text":"后看"}]]}"#,
                "ou_b",
            ),
        ];
        let rendered = render(&items);
        assert!(
            !rendered.contains("``````"),
            "adjacent fences never glue: {rendered}"
        );
        assert_eq!(
            rendered,
            concat!(
                "[01-02 03:04] 成员 1: [合并转发]\n",
                "  [01-02 03:04] 成员 1: [合并转发]\n",
                "    [01-02 03:04] 成员 2: 先看\n",
                "```\n",
                "code\n",
                "```\n",
                "      后看",
            ),
            "the fence leaves the row indent; the continuation indent resumes"
        );
    }

    #[test]
    fn a_row_whose_body_starts_with_a_fence_hoists_the_opener() {
        // A code-only body has no 首行 to put after the label: the header stands
        // alone so the opener still starts at column 0 (ADR-0131 §4.3).
        let mut lines = Vec::new();
        push_lines(
            &mut lines,
            "  ",
            "01-02 03:04",
            "成员 1",
            "```rust\nfn main() {}\n```",
        );
        assert_eq!(
            lines.join("\n"),
            "  [01-02 03:04] 成员 1:\n```rust\nfn main() {}\n```"
        );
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
        let rendered = message(&items);
        assert_eq!(
            rendered.lines().filter(|line| line.contains("一条")).count(),
            FORWARD_MAX_ITEMS
        );
        assert!(
            rendered.ends_with("（已截断，共 32 条）"),
            "the marker counts the whole forward: {rendered}"
        );
    }

    /// A trailing notice neither consumes a row slot nor truncates: exactly 30
    /// visible rows followed by `system` keep the plain footer, while a 31st
    /// visible row still cuts (ADR-0131 §3, §4.5).
    #[test]
    fn a_trailing_notice_does_not_truncate_the_row_cap() {
        let mut items = vec![row("om_root", None, "merge_forward", "{}", "ou_root")];
        for n in 0..30 {
            items.push(text(&format!("om_{n}"), "om_root", "一条", "ou_a"));
        }
        items.push(row(
            "om_sys",
            Some("om_root"),
            "system",
            r#"{"content":"{\"text\":\"群公告\"}"}"#,
            "ou_sys",
        ));
        let rendered = message(&items);
        assert_eq!(
            rendered.lines().filter(|line| line.contains("一条")).count(),
            FORWARD_MAX_ITEMS
        );
        assert!(
            rendered.ends_with("（共 30 条）"),
            "a trailing notice adds no cut: {rendered}"
        );
        assert!(!rendered.contains("已截断"), "{rendered}");

        let mut items = vec![row("om_root", None, "merge_forward", "{}", "ou_root")];
        for n in 0..31 {
            items.push(text(&format!("om_{n}"), "om_root", "一条", "ou_a"));
        }
        let rendered = message(&items);
        assert_eq!(
            rendered.lines().filter(|line| line.contains("一条")).count(),
            FORWARD_MAX_ITEMS
        );
        assert!(
            rendered.ends_with("（已截断，共 31 条）"),
            "a 31st visible row still cuts: {rendered}"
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
        let rendered = message(&items);
        assert!(
            rendered.chars().count() <= FORWARD_TEXT_CAP,
            "cap holds including header and footer"
        );
        assert!(rendered.contains('…'), "the cut row is marked: {rendered}");
        assert!(rendered.ends_with("（已截断，共 3 条）"));
    }

    /// §4.5: a successful message-level forward opens `[合并转发]` on its own
    /// line and ends with the count footer; the whole text stays inside the cap.
    #[test]
    fn a_message_level_forward_has_a_header_and_a_count_footer() {
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            text("om_a", "om_root", "第一条", "ou_a"),
            text("om_b", "om_root", "第二条", "ou_b"),
        ];
        assert_eq!(
            message(&items),
            concat!(
                "[合并转发]\n",
                "[01-02 03:04] 成员 1: 第一条\n",
                "[01-02 03:04] 成员 2: 第二条\n",
                "（共 2 条）",
            )
        );
    }

    /// §4.1/§4.3: a cap cut that lands inside a hoisted fence closes it with
    /// the opener's run before the `…`, so a following (quoted) reply can never
    /// be swallowed into an open code block.
    #[test]
    fn a_cut_inside_a_fence_closes_it() {
        use crate::feishu::card::sanitize::{closes_fence, opens_fence};

        let long = "x".repeat(FORWARD_TEXT_CAP + 500);
        let fenced = format!("```text\n{long}\n```");
        let post = serde_json::json!({
            "content": [[{ "tag": "md", "text": fenced }]]
        })
        .to_string();
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            row("om_f1", Some("om_root"), "merge_forward", "{}", "ou_a"),
            row("om_f2", Some("om_f1"), "merge_forward", "{}", "ou_a"),
            row("om_post", Some("om_f2"), "post", &post, "ou_a"),
            text("om_next", "om_root", "后续", "ou_b"),
        ];
        let rendered = message(&items);
        assert!(
            rendered.chars().count() <= FORWARD_TEXT_CAP,
            "cap holds including header and footer: {}",
            rendered.chars().count()
        );
        let mut open = None;
        for line in rendered.lines() {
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
        assert!(open.is_none(), "the cut fence is closed: {rendered}");
        assert!(
            rendered.ends_with("（已截断，共 4 条）"),
            "the footer is intact: {rendered}"
        );
    }

    /// The exact boundary: the first in-fence line is emitted with `used`
    /// landing on `budget - closer_room(run)`, so the next line overflows and
    /// the closer's fit check is the only thing standing between the output and
    /// an open fence. It must still emit the closer and the cut mark.
    #[test]
    fn a_cut_at_the_closer_reserve_boundary_still_closes_the_fence() {
        use crate::feishu::card::sanitize::{closes_fence, opens_fence};

        let total = 2;
        let cut_footer = format!("（已截断，共 {total} 条）");
        let plain_budget = FORWARD_TEXT_CAP.saturating_sub(
            FORWARD_HEADER.chars().count() + 2 + format!("（共 {total} 条）").chars().count(),
        );
        let budget =
            FORWARD_TEXT_CAP.saturating_sub(FORWARD_HEADER.chars().count() + 2 + cut_footer.chars().count());
        let header_line = "[01-02 03:04] 成员 1:";
        let opener = "```text";
        let used = header_line.chars().count() + 1 + opener.chars().count();
        let first = "x".repeat(budget - used - 1 - closer_room(3));
        assert!(
            used + 1 + first.chars().count() == budget - closer_room(3),
            "the first content line lands exactly on the closer-reserve boundary"
        );
        let fenced = format!("{opener}\n{first}\n{}\n```", "y".repeat(100));
        let rows_len = header_line.chars().count()
            + opener.chars().count()
            + first.chars().count()
            + 100
            + "```".chars().count()
            + 4;
        assert!(
            rows_len > plain_budget,
            "the tree is over the complete-footer budget, so the cut footer applies"
        );
        let post = serde_json::json!({
            "content": [[{ "tag": "md", "text": fenced }]]
        })
        .to_string();
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            row("om_post", Some("om_root"), "post", &post, "ou_a"),
            text("om_next", "om_root", "后续", "ou_b"),
        ];
        let rendered = message(&items);
        assert!(
            rendered.chars().count() <= FORWARD_TEXT_CAP,
            "cap holds including header and footer: {}",
            rendered.chars().count()
        );
        let mut open = None;
        for line in rendered.lines() {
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
        assert!(open.is_none(), "the boundary cut still closes the fence");
        assert!(rendered.contains('…'), "the cut mark is kept: {rendered}");
        assert!(
            rendered.ends_with(&cut_footer),
            "the footer is intact: {rendered}"
        );
    }

    /// The row-cap path with room to spare: the 30th included row leaves its
    /// own `md` fence open, a 31st visible row is dropped by the row cap, and
    /// the tree fits the character budget. The closer must still be emitted so
    /// the truncation footer is not read as code.
    #[test]
    fn a_row_cap_after_an_open_fence_still_closes_it() {
        let mut items = vec![row("om_root", None, "merge_forward", "{}", "ou_root")];
        for n in 0..(FORWARD_MAX_ITEMS - 1) {
            items.push(text(&format!("om_{n}"), "om_root", "一条", "ou_a"));
        }
        items.push(open_fenced_post("om_post", "om_root", "ou_a"));
        items.push(text("om_over", "om_root", "被截断", "ou_a"));

        let rendered = message(&items);
        assert_eq!(open_fence_at_end(&rendered), None, "{rendered}");
        assert!(
            rendered.ends_with("（已截断，共 31 条）"),
            "the truncation footer stays outside the fence: {rendered}"
        );
    }

    /// A complete transcript whose last row's `md` body leaves its fence open:
    /// the plain footer must still be read outside the block.
    #[test]
    fn a_complete_forward_closes_an_open_fence_before_the_footer() {
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            text("om_a", "om_root", "第一条", "ou_a"),
            open_fenced_post("om_post", "om_root", "ou_b"),
        ];
        let rendered = message(&items);
        assert_eq!(open_fence_at_end(&rendered), None, "{rendered}");
        assert!(rendered.ends_with("（共 2 条）"), "{rendered}");
    }

    /// A row that opens a fence and never closes it is closed before the next
    /// row starts, so the sibling line is never read as code (the gate's input:
    /// an unterminated fence in a non-final row).
    #[test]
    fn an_open_fence_in_a_row_closes_before_the_next_row() {
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            open_fenced_post("om_post", "om_root", "ou_a"),
            text("om_next", "om_root", "后续", "ou_b"),
        ];

        let rendered = message(&items);
        assert_eq!(
            rendered,
            concat!(
                "[合并转发]\n",
                "[01-02 03:04] 成员 1:\n",
                "```\n",
                "code\n",
                "```\n",
                "[01-02 03:04] 成员 2: 后续\n",
                "（共 2 条）",
            )
        );
        assert_eq!(open_fence_at_end(&rendered), None, "{rendered}");
    }

    /// The plain budget boundary: the rows fit it on paper, but the fenced
    /// row's content line cannot also reserve a closer, so the assembler cuts.
    /// The footer must say `已截断`, the fence must close, and the cut mark must
    /// be present.
    #[test]
    fn a_reserve_cut_inside_the_plain_budget_uses_the_cut_footer() {
        let total = 1;
        let plain_footer = format!("（共 {total} 条）");
        let plain_budget = FORWARD_TEXT_CAP
            .saturating_sub(FORWARD_HEADER.chars().count() + 2 + plain_footer.chars().count());
        let header = "[01-02 03:04] 成员 1:";
        let opener = "```text";
        let closer = "```";
        // header + opener + content + closer + three separators = the budget.
        let content = "x".repeat(
            plain_budget - (header.chars().count() + opener.chars().count() + closer.chars().count() + 3),
        );
        let post = serde_json::json!({
            "content": [[{ "tag": "md", "text": format!("{opener}\n{content}\n{closer}") }]]
        })
        .to_string();
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            row("om_post", Some("om_root"), "post", &post, "ou_a"),
        ];

        let rendered = message(&items);
        assert!(
            rendered.ends_with(&format!("（已截断，共 {total} 条）")),
            "a reserve cut must not keep the complete footer: {rendered}"
        );
        assert!(rendered.contains('…'), "the cut mark is present: {rendered}");
        assert_eq!(open_fence_at_end(&rendered), None, "{rendered}");
        assert!(rendered.chars().count() <= FORWARD_TEXT_CAP);
    }

    /// The same size with no fence reservation left to trip: the rows still fit
    /// the plain budget, so the footer stays complete and no cut mark appears.
    #[test]
    fn a_balanced_tree_at_the_plain_budget_keeps_the_plain_footer() {
        let total = 1;
        let plain_footer = format!("（共 {total} 条）");
        let plain_budget = FORWARD_TEXT_CAP
            .saturating_sub(FORWARD_HEADER.chars().count() + 2 + plain_footer.chars().count());
        let prefix = "[01-02 03:04] 成员 1: ";
        let body = "x".repeat(plain_budget - prefix.chars().count());
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            text("om_a", "om_root", &body, "ou_a"),
        ];

        let rendered = message(&items);
        assert!(
            rendered.ends_with(&plain_footer),
            "a balanced tree keeps the complete footer: {rendered}"
        );
        assert!(!rendered.contains('…'), "{rendered}");
        assert_eq!(rendered.chars().count(), FORWARD_TEXT_CAP);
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
        let rendered = render_rows(
            "om_root",
            &items,
            &read_rows(&items),
            &names,
            &HashMap::new(),
            &HashMap::new(),
            stamp,
        )
        .unwrap();
        assert_eq!(
            rendered.lines.iter().map(String::as_str).collect::<Vec<_>>(),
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
        let rendered = blocks_text(
            &render_forward(
                &feishu,
                "om_root",
                &items,
                Instant::now() + Duration::from_secs(2),
                stamp,
            )
            .await
            .expect("renders"),
        );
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
        let rendered = blocks_text(
            &render_forward(
                &feishu,
                "om_root",
                &items,
                Instant::now() + Duration::from_secs(2),
                stamp,
            )
            .await
            .expect("renders"),
        );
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
        let rendered = blocks_text(
            &render_forward(
                &feishu,
                "om_root",
                &items,
                Instant::now() + Duration::from_secs(2),
                stamp,
            )
            .await
            .expect("renders"),
        );
        assert_eq!(
            rendered,
            concat!(
                "[合并转发]\n",
                "[01-02 03:04] 成员 1: [卡片] 卡片正文\n",
                "（共 1 条）",
            ),
            "the row carries the rendered view behind §6's label"
        );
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

    /// A system notice inside a forward is not delivered: it emits no row and
    /// consumes no roster number (ADR-0131 §3, §C's `system_row` is 不读).
    #[test]
    fn a_system_row_is_not_rendered() {
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            row(
                "om_sys",
                Some("om_root"),
                "system",
                r#"{"content":"{\"text\":\"群公告\"}"}"#,
                "ou_sys",
            ),
            text("om_a", "om_root", "甲", "ou_a"),
        ];
        assert_eq!(render(&items), "[01-02 03:04] 成员 1: 甲");
    }

    #[test]
    fn a_forward_with_no_rows_degrades_to_none() {
        let items = vec![row("om_root", None, "merge_forward", "{}", "ou_root")];
        assert!(
            render_rows(
                "om_root",
                &items,
                &read_rows(&items),
                &HashMap::new(),
                &HashMap::new(),
                &HashMap::new(),
                stamp,
            )
            .is_none()
        );
    }

    /// AC1/AC2 (#1360): a row whose `parent_id` names another row of the same
    /// fetched set carries one compact marker before its body — the parent's
    /// stamp, the parent's roster label and its first rendered line — and the
    /// parent's own row is untouched.
    #[test]
    fn a_reply_row_marks_its_parent_in_the_same_forward() {
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            text("om_a", "om_root", "现在支持了吗？", "ou_a"),
            reply("om_b", "om_root", "支持了", "ou_b", "om_a"),
        ];
        assert_eq!(
            render(&items),
            concat!(
                "[01-02 03:04] 成员 1: 现在支持了吗？\n",
                "[01-02 03:04] 成员 2: ↪ 回复 [01-02 03:04] 成员 1: 现在支持了吗？\n",
                "  支持了",
            )
        );
    }

    /// AC3 (#1360): a parent outside the fetched set emits no marker and no
    /// extra read — the reply body alone still renders.
    #[test]
    fn a_reply_to_a_parent_outside_the_set_has_no_marker() {
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            reply("om_b", "om_root", "收到", "ou_b", "om_missing"),
        ];
        assert_eq!(render(&items), "[01-02 03:04] 成员 1: 收到");
    }

    /// The forward container is not a row, so replying to it is not a reply to
    /// anything the transcript shows; an `Ignored` notice has no label either.
    #[test]
    fn a_reply_to_the_container_or_a_notice_has_no_marker() {
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            row(
                "om_sys",
                Some("om_root"),
                "system",
                r#"{"content":"{\"text\":\"群公告\"}"}"#,
                "ou_sys",
            ),
            reply("om_b", "om_root", "收到", "ou_b", "om_root"),
            reply("om_c", "om_root", "也收到", "ou_b", "om_sys"),
        ];
        assert_eq!(
            render(&items),
            concat!("[01-02 03:04] 成员 1: 收到\n", "[01-02 03:04] 成员 1: 也收到",)
        );
    }

    /// §4.4's stamp comes from the parent's `create_time`; a parent without one
    /// drops the `[…]` group instead of rendering empty brackets.
    #[test]
    fn a_reply_marker_omits_the_stamp_when_the_parent_has_none() {
        let mut parent = text("om_a", "om_root", "父行", "ou_a");
        parent.create_time = None;
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            parent,
            reply("om_b", "om_root", "回复", "ou_a", "om_a"),
        ];
        assert_eq!(
            render(&items),
            concat!(
                "成员 1: 父行\n",
                "[01-02 03:04] 成员 1: ↪ 回复 成员 1: 父行\n",
                "  回复",
            )
        );
    }

    /// AC (nested forwards, #1360): the rule and the indent are the writer's,
    /// so a reply two levels deep is marked at that depth.
    #[test]
    fn a_nested_forwards_reply_uses_the_same_rule_and_indent() {
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            row("om_f1", Some("om_root"), "merge_forward", "{}", "ou_a"),
            text("om_a", "om_f1", "父行", "ou_a"),
            reply("om_b", "om_f1", "回复", "ou_a", "om_a"),
        ];
        assert_eq!(
            render(&items),
            concat!(
                "[01-02 03:04] 成员 1: [合并转发]\n",
                "  [01-02 03:04] 成员 1: 父行\n",
                "  [01-02 03:04] 成员 1: ↪ 回复 [01-02 03:04] 成员 1: 父行\n",
                "    回复",
            )
        );
    }

    /// ADR-0009's depth-1 scope: a reply to a reply quotes the parent's own
    /// first line, not the parent's marker, so a chain never nests.
    #[test]
    fn a_reply_to_a_reply_does_not_nest_its_marker() {
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            text("om_a", "om_root", "原始", "ou_a"),
            reply("om_b", "om_root", "一级回复", "ou_a", "om_a"),
            reply("om_c", "om_root", "二级回复", "ou_a", "om_b"),
        ];
        assert_eq!(
            render(&items),
            concat!(
                "[01-02 03:04] 成员 1: 原始\n",
                "[01-02 03:04] 成员 1: ↪ 回复 [01-02 03:04] 成员 1: 原始\n",
                "  一级回复\n",
                "[01-02 03:04] 成员 1: ↪ 回复 [01-02 03:04] 成员 1: 一级回复\n",
                "  二级回复",
            )
        );
    }

    /// AC4 (#1360): the marker is part of the row body, so a marked deep tree
    /// is still cut at [`FORWARD_TEXT_CAP`] with the end marker's count of the
    /// whole forward unchanged.
    #[test]
    fn a_marked_tree_keeps_the_caps_and_the_whole_row_count() {
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            row("om_f1", Some("om_root"), "merge_forward", "{}", "ou_a"),
            row("om_f2", Some("om_f1"), "merge_forward", "{}", "ou_a"),
            text("om_parent", "om_f2", "父", "ou_a"),
            reply("om_reply", "om_f2", &"回".repeat(5000), "ou_a", "om_parent"),
        ];
        let rendered = message(&items);
        assert!(
            rendered.chars().count() <= FORWARD_TEXT_CAP,
            "cap holds including header and footer"
        );
        assert!(rendered.contains('↪'), "the marker is part of the cut tree");
        assert!(
            rendered.ends_with("（已截断，共 4 条）"),
            "the count is every row, marked or not: {rendered}"
        );
    }

    /// AC5 (#1360): the parent is inside the already-fetched set, so the marker
    /// adds no `get_message` and no `user_name` call; a parent outside it adds
    /// none either. The resolved name wins over the member index.
    #[tokio::test]
    async fn a_reply_marker_costs_no_extra_read() {
        let mut platform = RecordingPlatform::new();
        platform.user_names.insert("ou_a".into(), "李明".into());
        let platform = Arc::new(platform);
        let feishu: Arc<dyn Platform> = platform.clone();
        let items = vec![
            row("om_root", None, "merge_forward", "{}", "ou_root"),
            text("om_a", "om_root", "父", "ou_a"),
            reply("om_b", "om_root", "子", "ou_b", "om_a"),
            reply("om_c", "om_root", "孤儿回复", "ou_b", "om_missing"),
        ];
        let rendered = blocks_text(
            &render_forward(
                &feishu,
                "om_root",
                &items,
                Instant::now() + Duration::from_secs(2),
                stamp,
            )
            .await
            .expect("renders"),
        );
        assert!(rendered.contains("↪ 回复 [01-02 03:04] 李明: 父"), "{rendered}");
        assert_eq!(
            platform.user_name_calls.lock().unwrap().clone(),
            vec!["ou_a".to_string(), "ou_b".to_string()],
            "one lookup per distinct sender, no lookup for the parent"
        );
        assert!(
            platform.get_message_calls.lock().unwrap().is_empty(),
            "the parent is in the fetched set"
        );
        assert!(
            platform.card_view_reads.lock().unwrap().is_empty(),
            "no card is involved"
        );
    }

    /// §4.4: the excerpt is the parent's *rendered* body, so a card parent's
    /// view prose is quoted rather than its raw JSON.
    #[tokio::test]
    async fn a_reply_marker_excerpts_the_parents_rendered_card_prose() {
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
            reply("om_b", "om_root", "看到了", "ou_b", "om_card"),
        ];
        let rendered = blocks_text(
            &render_forward(
                &feishu,
                "om_root",
                &items,
                Instant::now() + Duration::from_secs(2),
                stamp,
            )
            .await
            .expect("renders"),
        );
        assert!(
            rendered.contains("↪ 回复 [01-02 03:04] 成员 1: [卡片] 卡片正文"),
            "{rendered}"
        );
        assert!(
            !rendered.contains("json_card"),
            "the marker never quotes raw JSON: {rendered}"
        );
    }
}
