//! One inbound message's path-independent prompt contribution (ADR-0131,
//! ticket #1364): what the payload says, read once, before a path shapes it.
//!
//! [`read_payload`] is pure — no platform, no clock — and every shape is the
//! payload's own fact (`json_card`, `content_v2`, `elements`, `items`), never a
//! comparison of rendered text. Hydration (a card view, a forward tree) and the
//! three path policies arrive with #1365; this module only reads, and `matrix`
//! is the executable form of ADR-0131's §C table.
//!
//! The view's fields are one model: a path reads the ones it needs, so a field
//! no path reads yet (the `kind` the matrix names, a ref's source, the block
//! vocabulary #1359/#1360 emit) is not dead code — #1365 is its first reader.
#![allow(dead_code)]

mod content;

use crate::feishu::card::quote::QuotedView;
use crate::feishu::message::FileRef;

/// The body a payload with nothing readable contributes, and the sentinel the
/// receive path still compares against until #1365 deletes it (ADR-0131 §6).
pub(crate) const UNREADABLE: &str = "[其他消息]";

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
    fn render(&self) -> String {
        match self {
            Self::Prose(text) | Self::Marker(text) => text.clone(),
            Self::Rule => "---".to_string(),
            Self::Reply { stamp, name, excerpt } => format!("↪ 回复 [{stamp}] {name}: {excerpt}"),
            Self::Code { lang, body } => {
                let fence = "`".repeat(longest_backtick_run(body).max(2) + 1);
                let lang = lang.as_deref().unwrap_or_default();
                format!("{fence}{lang}\n{body}\n{fence}")
            }
        }
    }
}

/// The longest run of backticks in `text`, so a code fence is always longer
/// than any run inside it (ADR-0131 §4.1).
fn longest_backtick_run(text: &str) -> usize {
    text.split(|c| c != '`').map(str::len).max().unwrap_or_default()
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

/// One message, read once (ADR-0131 §1).
pub(crate) struct InboundView {
    pub kind: MessageKind,
    pub origin: Origin,
    pub blocks: Vec<Block>,
    pub images: Vec<ImageRef>,
    pub files: Vec<FileRef>,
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
    /// the bounded read). Today's rule: the view's prose replaces the body with
    /// no `[卡片]` label (#1357 adds it), and its `img_key`s join the payload's,
    /// deduplicated by key (§5.2).
    pub(crate) fn apply_card_view(&mut self, view: QuotedView) {
        self.origin = Origin::CardView;
        if let Some(text) = view.text {
            self.blocks = vec![Block::Prose(text)];
        }
        for key in view.image_keys {
            if !self.images.iter().any(|image| image.key == key) {
                self.images.push(ImageRef {
                    key,
                    source: ImageSource::CardView,
                });
            }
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
        MessageKind::ShareChat => content::read_media(MessageKind::ShareChat),
        MessageKind::ShareUser => content::read_media(MessageKind::ShareUser),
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
