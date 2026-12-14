//! One inbound message's path-independent prompt contribution (ADR-0131): what
//! the payload says, read once, before a path shapes it.
//!
//! [`read_payload`] is pure — no platform, no clock — and every shape is the
//! payload's own fact (`json_card`, `content_v2`, `elements`, `items`), never a
//! comparison of rendered text. [`hydrate`] fills in the three reads that need
//! the platform (a card view, a forward tree, a share's name), and [`render`]
//! applies one of the three path policies to the result. `matrix` is the
//! executable form of ADR-0131's §C table.
//!
//! The view's fields are one model: a path reads the ones it needs, so a field
//! no path reads yet (a ref's source, the block vocabulary #1359/#1360 emit) is
//! not dead code — its owning ticket is the reader.
mod content;

use crate::feishu::Platform;
use crate::feishu::card::quote::{QuotedView, quoted_view};
use crate::feishu::card::sanitize::{closes_fence, opens_fence};
use crate::feishu::client::FetchedItem;
use crate::feishu::event::Mention;
use crate::feishu::message::{FileRef, replace_mentions};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// ADR-0131 §7's path policy: the cap a non-forward quote may occupy, and the
/// cap a merged forward's tree keeps on every path (`forward`'s own assemble).
pub(crate) const QUOTE_TEXT_CAP: usize = 2000;
pub(crate) const FORWARD_TEXT_CAP: usize = 4000;

/// How long a card's rendered-view read may take, and how long a forward's
/// `get_message` fetch (or tree render) may take; the quote's two budgets are
/// the outer race and the renderer's own share of it.
pub(crate) const CARD_VIEW_BUDGET: Duration = Duration::from_millis(500);
pub(crate) const FORWARD_FETCH_BUDGET: Duration = Duration::from_millis(1500);
pub(crate) const QUOTE_INNER_BUDGET: Duration = Duration::from_millis(1400);
pub(crate) const QUOTE_TOTAL_BUDGET: Duration = Duration::from_millis(1500);

/// The total a name lookup may spend — one sender in a forward's roster, or one
/// share's chat/user target. Past it the stable label or `[分享]` stands
/// (ADR-0131 §7).
pub(crate) const NAME_LOOKUP_BUDGET: Duration = Duration::from_millis(500);

/// The body a payload with nothing readable contributes, and the body that
/// decides an `interactive` message still needs its rendered view (ADR-0131
/// §3, §6).
pub(crate) const UNREADABLE: &str = "[其他消息]";

/// ADR-0131 §6's label for a rendered card view, applied where the view folds
/// into the body so every path carries it from one place. An inline client card
/// gets none — the user typed that text — and a view with no prose keeps
/// [`UNREADABLE`]. The token takes no trailing space: the inline form adds one,
/// and a label on its own line ends there.
const CARD_LABEL: &str = "[卡片]";

/// Every `msg_type` ADR-0131 §3 names, plus `Unknown`. [`read_payload`] and
/// the matrix both match it exhaustively, so a new kind cannot be folded into
/// `Unknown` without naming its reader and its cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MessageKind {
    Text,
    Post,
    Image,
    File,
    Audio,
    Media,
    Video,
    Sticker,
    ShareChat,
    ShareUser,
    MergeForward,
    Interactive,
    System,
    Unknown,
}

impl MessageKind {
    /// The kind a wire `msg_type` names. A type Feishu has not sent yet reads
    /// `Unknown` — never dropped silently, never mistaken for a known kind.
    fn of(msg_type: &str) -> Self {
        match msg_type {
            "text" => Self::Text,
            "post" => Self::Post,
            "image" => Self::Image,
            "file" => Self::File,
            "audio" => Self::Audio,
            "media" => Self::Media,
            "video" => Self::Video,
            "sticker" => Self::Sticker,
            "share_chat" => Self::ShareChat,
            "share_user" => Self::ShareUser,
            "merge_forward" => Self::MergeForward,
            "interactive" => Self::Interactive,
            "system" => Self::System,
            _ => Self::Unknown,
        }
    }
}

/// What a `share_chat` / `share_user` payload points at: the chat or the user
/// whose display name the body names (#1366). The id is cola's own read key
/// only — no path renders it, because a failed lookup keeps `[分享]`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum ShareTarget {
    Chat(String),
    User(String),
}

/// Where a view's body came from — the fact a path may branch on instead of
/// re-parsing the payload (ADR-0131 §1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    /// A `text` message's own `text` field.
    Typed,
    /// A `post` message's blocks.
    RichText,
    /// The client's inline card wrapper (`content`/`content_v2`): the user's
    /// typed text, never labelled.
    InlineCard,
    /// A CardKit wrapper or a raw 1.0 card: the body waits for the view.
    CardView,
    /// A merged forward: the body waits for the tree.
    Forward,
    /// An image, file, voice, video, sticker or share marker.
    Media,
    /// Nothing readable; the per-type placeholder stands.
    Placeholder,
    /// A `system` notice the prompt never sees.
    Ignored,
}

/// One block of a body (ADR-0131 §1, §4.1). Prose, code and rules are the
/// shapes a `post` paragraph can take; markers are an attachment's position and
/// the per-type labels; a reply is the marker a forward row carries (#1360).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Block {
    Prose(String),
    Code {
        lang: Option<String>,
        body: String,
    },
    Marker(String),
    Rule,
    Reply {
        stamp: String,
        name: String,
        excerpt: String,
    },
}

impl Block {
    pub(crate) fn render(&self) -> String {
        match self {
            Self::Prose(text) | Self::Marker(text) => text.clone(),
            Self::Rule => "---".to_string(),
            // A parent without a `create_time` has no stamp: the marker drops
            // the whole `[…]` group rather than emitting empty brackets
            // (ADR-0131 §4.4).
            Self::Reply { stamp, name, excerpt } if stamp.is_empty() => {
                format!("↪ 回复 {name}: {excerpt}")
            }
            Self::Reply { stamp, name, excerpt } => format!("↪ 回复 [{stamp}] {name}: {excerpt}"),
            Self::Code { lang, body } => {
                let fence = "`".repeat(longest_backtick_run(body).max(2) + 1);
                let lang = lang.as_deref().unwrap_or_default();
                format!("{fence}{lang}\n{body}\n{fence}")
            }
        }
    }

    fn strip_mentions(&mut self, mentions: &[Mention], bot_open_id: &str) {
        match self {
            // Code is literal: a `@_user_N` inside it is code, and the body's
            // indentation must survive (ADR-0131 §4.1).
            Self::Code { .. } => {}
            // A block's whitespace is significant: four leading spaces are an
            // indented code block and two trailing spaces a hard break, so the
            // stripper only replaces tokens and leaves both edges alone.
            Self::Prose(text) | Self::Marker(text) => {
                *text = replace_mentions(text, mentions, bot_open_id);
            }
            Self::Reply { stamp, name, excerpt } => {
                *stamp = replace_mentions(stamp, mentions, bot_open_id);
                *name = replace_mentions(name, mentions, bot_open_id);
                *excerpt = replace_mentions(excerpt, mentions, bot_open_id);
            }
            Self::Rule => {}
        }
    }
}

/// The longest run of backticks in `text`, so a code fence is always longer
/// than any run inside it (ADR-0131 §4.1).
fn longest_backtick_run(text: &str) -> usize {
    text.split(|c| c != '`').map(str::len).max().unwrap_or_default()
}

/// The three paths ADR-0131 §2 names. The path decides attachments, labels and
/// caps; it never decides what the message is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Path {
    Direct,
    Quoted,
    ForwardRow,
}

/// What one path makes of a view: the prompt text, and the refs it downloads.
/// A `ForwardRow` keeps none — its body carries the markers only (§5.1).
pub(crate) struct Rendered {
    pub text: String,
    pub images: Vec<String>,
    pub files: Vec<FileRef>,
}

/// Render one hydrated view through `path` (ADR-0131 §2, §7). This is the only
/// place that decides the quote's prefix and cap and whether refs are attached;
/// a notice (`Origin::Ignored`) renders nothing on every path, so no caller can
/// deliver it.
pub(crate) fn render(view: &InboundView, path: Path) -> Rendered {
    if view.origin == Origin::Ignored {
        return Rendered {
            text: String::new(),
            images: Vec::new(),
            files: Vec::new(),
        };
    }
    let text = match path {
        Path::Direct | Path::ForwardRow => view.body(),
        Path::Quoted => {
            let cap = match view.kind {
                MessageKind::MergeForward => FORWARD_TEXT_CAP,
                _ => QUOTE_TEXT_CAP,
            };
            let body = cap_quoted(&view.body(), cap);
            // A parent that contributes nothing gets no quote header and no
            // refs (ADR-0131 §6); the caller's empty-source guard then skips
            // injection entirely.
            if body.is_empty() {
                return Rendered {
                    text: String::new(),
                    images: Vec::new(),
                    files: Vec::new(),
                };
            }
            format!("[引用消息]:\n{body}")
        }
    };
    let attaches = path != Path::ForwardRow;
    Rendered {
        text,
        images: if attaches {
            view.images.iter().map(|image| image.key.clone()).collect()
        } else {
            Vec::new()
        },
        files: if attaches { view.files.clone() } else { Vec::new() },
    }
}

/// Cut a quote body to `cap` characters without ending inside a fenced block.
/// A body whose blind cut ends outside a fence is returned exactly as
/// `chars().take(cap)` — the plain-text byte behaviour. A cut that lands inside
/// a fence is rebuilt line by line with the same
/// [`opens_fence`]/[`closes_fence`] state machine the forward transcript's cut
/// uses, reserving the opener's run so a closer always fits before the cap
/// (ADR-0131 §4.1, §4.3).
fn cap_quoted(body: &str, cap: usize) -> String {
    let taken = body.chars().take(cap).collect::<String>();
    if open_fence(&taken).is_none() {
        return taken;
    }
    let mut out = String::new();
    let mut used = 0usize;
    let mut open: Option<usize> = None;
    for line in body.lines() {
        let separator = usize::from(!out.is_empty());
        let closes = open.is_some_and(|run| closes_fence(line, run));
        let opening = match open {
            None => opens_fence(line).filter(|run| !closes_fence(line, *run)),
            Some(_) => None,
        };
        let reserve = match (open, closes) {
            (Some(run), false) => run + 1,
            (None, _) if opening.is_some() => opening.unwrap_or_default() + 1,
            _ => 0,
        };
        let line_len = line.chars().count();
        if used + separator + line_len + reserve <= cap {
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
        if let Some(run) = open {
            // Stop at the line boundary and close the opener's run; the reserve
            // guaranteed the room.
            if used + separator + run <= cap {
                if separator == 1 {
                    out.push('\n');
                }
                out.push_str(&"`".repeat(run));
                open = None;
            }
        } else if opening.is_none() {
            // Outside a fence the blind cut may stop mid-line, as before.
            let room = cap.saturating_sub(used + separator);
            if room > 0 {
                if separator == 1 {
                    out.push('\n');
                }
                out.extend(line.chars().take(room));
            }
        }
        break;
    }
    if let Some(run) = open {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&"`".repeat(run));
    }
    out
}

/// The fence left open after `text`, using the same state machine the quote
/// cut rebuilds with.
fn open_fence(text: &str) -> Option<usize> {
    let mut open = None;
    for line in text.lines() {
        open = match open {
            Some(run) if closes_fence(line, run) => None,
            Some(run) => Some(run),
            None => opens_fence(line).filter(|run| !closes_fence(line, *run)),
        };
    }
    open
}

/// One image a payload carries, and where the key came from (§5.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImageRef {
    pub key: String,
    pub source: ImageSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImageSource {
    /// A key the payload itself carries: an `image` message's `image_key`, or a
    /// `post`/inline `img` element's.
    Payload,
    /// A rendered card view's `img_key` — the only place a 2.0 card's image is.
    CardView,
}

/// One message, read once (ADR-0131 §1). `Clone` lets a path fold a derived
/// state (card prose, mention names) onto a copy without mutating the stored
/// view.
#[derive(Clone)]
pub(crate) struct InboundView {
    pub kind: MessageKind,
    pub origin: Origin,
    pub blocks: Vec<Block>,
    pub images: Vec<ImageRef>,
    pub files: Vec<FileRef>,
    /// A share message's target, kept out of the body until a bounded lookup
    /// answers; every other kind leaves it empty (#1366).
    pub share: Option<ShareTarget>,
}

impl InboundView {
    /// The body, path-independent: one line per block (ADR-0131 §4.1).
    pub(crate) fn body(&self) -> String {
        self.blocks
            .iter()
            .map(Block::render)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Fold in a rendered card view — the pure half of hydration (#1365 owns
    /// the bounded read): the view's prose replaces the body behind
    /// [`CARD_LABEL`], and its `img_key`s join the payload's, deduplicated by
    /// key (§5.2). A 2.0 view means the raw payload was the fallback, so its raw
    /// keys are dropped; a 1.0 view leaves them as the card's own. A view with
    /// no prose leaves the placeholder standing.
    pub(crate) fn apply_card_view(&mut self, view: QuotedView) {
        self.origin = Origin::CardView;
        // A 2.0 view means the raw payload was Feishu's legacy fallback copy:
        // its raw image keys are the upgrade illustration, so only the view's
        // keys survive. A 1.0 view (no schema) leaves the payload's keys as the
        // card's own and joins the view's, deduplicated below (§5.2).
        if view.schema.as_deref() == Some("2.0") {
            self.images.retain(|image| image.source != ImageSource::Payload);
        }
        if let Some(text) = view.text {
            self.blocks = card_blocks(text);
        }
        // Every file keeps its marker on every path (§5.1), after the prose's
        // last line; the card view replaces only the body.
        self.append_file_markers();
        for key in view.image_keys {
            if !self.images.iter().any(|image| image.key == key) {
                self.images.push(ImageRef {
                    key,
                    source: ImageSource::CardView,
                });
            }
        }
    }

    /// Whether a rendered card view is still due (#1365 keeps today's rule
    /// exactly): the reader gives an `interactive` this origin only when its
    /// shape has no readable inline body — a CardKit/1.0 wrapper, a keyless
    /// payload, or an inline wrapper with no text or files. The shape decides;
    /// no rendered string is compared (ADR-0131 §3).
    pub(crate) fn wants_card_view(&self) -> bool {
        self.kind == MessageKind::Interactive && self.origin == Origin::CardView
    }

    /// Fold a resolved share name into the body — the pure half of hydration
    /// (#1366 owns the bounded read): a share's whole body is its marker, so
    /// the label replaces it. No name, or a blank one, keeps `[分享]`. The
    /// payload carries the id, never a display name, and the id is not rendered
    /// even when the lookup fails.
    pub(crate) fn apply_share_name(&mut self, name: Option<&str>) {
        let Some(name) = name.map(str::trim).filter(|name| !name.is_empty()) else {
            return;
        };
        // A name is one line: a newline would break the row the marker sits on,
        // and runs of whitespace are not the card's structure.
        let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
        self.blocks = vec![Block::Marker(format!("[分享: {name}]"))];
    }

    /// Append one `[文件: name]` marker per file after the body (§5.1). Called
    /// once by a successful card fold or by a failed/timeout read, so the
    /// marker is present either way and never duplicated.
    fn append_file_markers(&mut self) {
        self.blocks.extend(content::file_markers(&self.files));
    }

    /// Replace @mention placeholders in every block (ADR-0131 §3): the bot's
    /// own mention is dropped when the caller knows its open_id, others become
    /// `@名字`.
    pub(crate) fn strip_mentions(&mut self, mentions: &[Mention], bot_open_id: &str) {
        if mentions.is_empty() {
            return;
        }
        for block in &mut self.blocks {
            block.strip_mentions(mentions, bot_open_id);
        }
    }

    fn with_images(mut self, images: Vec<ImageRef>) -> Self {
        self.images = images;
        self
    }

    fn with_files(mut self, files: Vec<FileRef>) -> Self {
        self.files = files;
        self
    }
}

/// The body a rendered card view contributes (§6): the label leads the prose,
/// unless that prose's first line opens a fence — pasting it in front would put
/// the opener mid-line, hide it from `forward::push_lines` and leave the
/// payload's closer to open a stray block (§4.3). Then the label takes its own
/// line and the fence keeps column 0.
fn card_blocks(text: String) -> Vec<Block> {
    let opens_with_a_fence = text
        .lines()
        .next()
        .is_some_and(|line| opens_fence(line).is_some());
    if opens_with_a_fence {
        vec![Block::Marker(CARD_LABEL.to_string()), Block::Prose(text)]
    } else {
        vec![Block::Prose(format!("{CARD_LABEL} {text}"))]
    }
}

/// Fill in the read a view still needs (ADR-0131 §1): a merged forward's tree,
/// a card's rendered view, or a share's display name. `items` is the quote's
/// already-fetched tree, so a quoted forward pays one `get_message`, not two;
/// `None` lets the direct path fetch its own. Every read is bounded by
/// `deadline` and its type's budget, and a failed or slow read leaves the
/// placeholder standing.
pub(crate) async fn hydrate(
    feishu: &Arc<dyn Platform>,
    view: &mut InboundView,
    message_id: &str,
    items: Option<&[FetchedItem]>,
    deadline: Instant,
) {
    if view.share.is_some() {
        hydrate_share(feishu, view, deadline).await;
        return;
    }
    if view.origin != Origin::Forward {
        hydrate_card(feishu, view, message_id, deadline).await;
        return;
    }
    if let Some(items) = items {
        hydrate_forward(feishu, view, message_id, items, deadline).await;
        return;
    }
    let slice = remaining(deadline).min(FORWARD_FETCH_BUDGET);
    match tokio::time::timeout(slice, feishu.get_message(message_id)).await {
        Ok(Ok(message)) => {
            hydrate_forward(feishu, view, message_id, &message.items, deadline).await;
        }
        Ok(Err(e)) => tracing::debug!("forwarded message {} fetch failed: {}", message_id, e),
        Err(_) => tracing::debug!("forwarded message {} fetch timed out", message_id),
    }
}

/// One share-name read, capped at [`NAME_LOOKUP_BUDGET`] and the caller's
/// deadline. The payload's id decides which lookup runs; a failed, slow or
/// empty answer keeps `[分享]`, so the share never loses its slot in the prompt
/// (#1366).
async fn hydrate_share(feishu: &Arc<dyn Platform>, view: &mut InboundView, deadline: Instant) {
    let Some(target) = view.share.clone() else {
        return;
    };
    let slice = remaining(deadline).min(NAME_LOOKUP_BUDGET);
    // A spent deadline must not issue a request whose answer is discarded.
    if slice.is_zero() {
        return;
    }
    let lookup = async {
        match &target {
            ShareTarget::Chat(id) => feishu.chat_name(id).await,
            ShareTarget::User(id) => feishu.user_name(id).await,
        }
    };
    match tokio::time::timeout(slice, lookup).await {
        Ok(Ok(name)) => view.apply_share_name(name.as_deref()),
        Ok(Err(e)) => tracing::debug!("share name lookup failed: {e}"),
        Err(_) => tracing::debug!("share name lookup timed out"),
    }
}

/// Replace a forward view's blocks with a successful transcript — the message
/// header, rows and count footer (ADR-0131 §4.5); a failed or empty tree keeps
/// the reader's `[合并转发]` marker and adds no footer (§3).
pub(crate) async fn hydrate_forward(
    feishu: &Arc<dyn Platform>,
    view: &mut InboundView,
    message_id: &str,
    items: &[FetchedItem],
    deadline: Instant,
) {
    if let Some(blocks) = crate::feishu::forward::render_forward(
        feishu,
        message_id,
        items,
        deadline,
        crate::feishu::forward::local_stamp,
    )
    .await
    {
        view.blocks = blocks;
    }
}

/// One rendered-view read, capped at [`CARD_VIEW_BUDGET`] and the caller's
/// deadline. A slow or failed answer keeps the placeholder; the raw card JSON
/// never reaches a prompt.
pub(crate) async fn hydrate_card(
    feishu: &Arc<dyn Platform>,
    view: &mut InboundView,
    message_id: &str,
    deadline: Instant,
) {
    if !view.wants_card_view() {
        return;
    }
    let slice = remaining(deadline).min(CARD_VIEW_BUDGET);
    match tokio::time::timeout(slice, feishu.get_card_view(message_id)).await {
        Ok(Ok(card)) => {
            let card = quoted_view(&card);
            if card.text.is_none() {
                tracing::debug!("card {} has no readable prose", message_id);
            }
            view.apply_card_view(card);
        }
        Ok(Err(e)) => {
            tracing::debug!("card {} view fetch failed: {}", message_id, e);
            view.append_file_markers();
        }
        Err(_) => {
            tracing::debug!("card {} view read timed out", message_id);
            view.append_file_markers();
        }
    }
}

/// What is left of a deadline, never negative.
fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

/// Read one message payload into its view. Pure: the payload decides every
/// shape, so no caller has to compare rendered strings (ADR-0131 §3, §9).
pub(crate) fn read_payload(msg_type: &str, content: &str) -> InboundView {
    let kind = MessageKind::of(msg_type);
    let payload: Option<serde_json::Value> = serde_json::from_str(content).ok();
    let payload = payload.as_ref();
    match kind {
        MessageKind::Text => content::read_text(payload),
        MessageKind::Post => content::read_post(payload),
        MessageKind::Image => content::read_image(payload),
        MessageKind::File => content::read_file(payload),
        MessageKind::Audio => content::read_media(MessageKind::Audio),
        MessageKind::Media => content::read_media(MessageKind::Media),
        MessageKind::Video => content::read_media(MessageKind::Video),
        MessageKind::Sticker => content::read_media(MessageKind::Sticker),
        MessageKind::ShareChat => content::read_share(MessageKind::ShareChat, payload),
        MessageKind::ShareUser => content::read_share(MessageKind::ShareUser, payload),
        MessageKind::MergeForward => content::read_merge_forward(),
        MessageKind::Interactive => content::read_interactive(payload),
        MessageKind::System => content::read_system(),
        MessageKind::Unknown => content::read_unknown(),
    }
}

/// ADR-0131 §C's matrix plus the reader's own vocabulary cases; test-only,
/// so the declaration sits last — the structure guard ends a production region
/// at the last `#[cfg(test)]` module.
#[cfg(test)]
mod matrix;
