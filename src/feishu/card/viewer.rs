//! The **File Viewer** card (ADR-0083 §3, §5): one **Host** file shown as a
//! command card — a standalone message that joins no **Card Chain**, is never
//! written to the **Chain Record** and is never reaped, exactly like `/dir`,
//! `/switch` and `/help`.
//!
//! The card names the file it shows — the **resolved** path, its size and its
//! type — so two similarly named files are never ambiguous, and it shapes the
//! preview by what the bytes *are* (§6): a text file is a fenced code block
//! carrying the extension's language token (or `plain_text` when the platform
//! has no token for it), a delimited-text file (`.csv`/`.tsv`) is a markdown
//! table, because that is what those bytes are. Everything is held to this
//! card family's budget: one fenced block per element (never a half-open
//! fence), the table capped at the platform's row limit, and the whole preview
//! within [`MAX_CARD_JSON_CHARS`] — a preview that would outgrow the card says
//! it was cut instead of shipping a rejected card.
//!
//! It carries 「📂 所在目录」 (open the Directory Browser at the file's parent)
//! and, when it was opened *from* a browse listing, 「← 返回目录」 with that
//! listing's whole state — both payloads are the browse handler's own
//! [`BrowseView`] shape, so neither can drift from the browse card (#742 wires
//! the row that passes `return_to`; #739/#740/#741/#744 extend the render).
//!
//! An **HTML page** (the path spells `.html`/`.htm`; the bytes are still text,
//! so CONTENT keeps deciding the kind) leads with 「🌐 预览网页」 instead
//! (#774): the platform renders an uploaded `.html` in the *client's* file
//! preview — measured 2026-10-18, inline `<script>` included — and no card
//! component can. The card keeps its source preview and says nothing else: the
//! label is the whole explanation.
//!
//! A **Markdown** file (the path spells `.md`/`.markdown`/`.mark`) keeps the
//! fenced source as its view and offers its RENDERED text behind 「📖 渲染预览」
//! (#781): the card `markdown` element renders the file itself, one stateless
//! payload-driven rebuild away — the same rebuild the pager uses. A render that
//! would outgrow the card's preview budget is not offered at all; the complete,
//! uncapped render stays the 「发为文件」 File Message's own client preview.

use serde_json::json;

use crate::backend::file_content::human_size;
use crate::config::ThreadKey;

use super::lang::{PLAIN_TEXT, language_token};
use super::sanitize::{CardMarkdown, MAX_TABLE_ROWS, serialized_len};
use super::session::{BrowseView, browse_view_value, pager_element};
use super::shell::card_shell;
use super::tool_render::{FileDelivery, delivery_suffix, file_image_element};
use super::{FEISHU_CARD_LIMIT_BYTES, MAX_CARD_JSON_CHARS, fenced_code};

/// What the viewer decided a file's bytes are (§6): decided by CONTENT — magic
/// bytes first, then UTF-8 validity — never by the file's name.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ViewerKind {
    /// UTF-8 text: a fenced code block with the extension's language token.
    Text,
    /// UTF-8 text past the preview read cap: no preview (the bytes are too
    /// large), but still named as TEXT — 「文本（过大，未预览）」 — and delivered
    /// as a File Message. Content decides this, so a big UTF-8 text file is
    /// never labelled 二进制 (finding #739 §5).
    TextTooLarge,
    /// Delimited text (`.csv`/`.tsv`): a markdown table.
    Delimited,
    /// An image (by magic bytes): embedded in the card when Feishu accepts it,
    /// else delivered as a File Message.
    Image,
    /// A non-text file (a known binary, or an unknown non-UTF-8 file): no
    /// preview, delivered as a File Message.
    Binary,
}

impl ViewerKind {
    /// The type the card names, alongside the extension.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Text | Self::TextTooLarge => "文本",
            Self::Delimited => "表格",
            Self::Image => "图片",
            Self::Binary => "二进制",
        }
    }
}

/// Which of a markdown file's two renderings a **File Viewer** card shows
/// (#781): the faithful fenced source block — what the card opens on — or the
/// rendered text. `None` on a payload is the default, the SOURCE; every
/// non-markdown preview ignores it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ViewerView {
    /// The file's text as one `markdown` element — Feishu renders it. The
    /// reader asks for this one explicitly: a long document rendered whole
    /// floods a phone screen, so it is opt-in.
    Rendered,
    /// The fenced code block showing the file verbatim — the default for every
    /// text file, and the only faithful view of arbitrary markdown.
    Source,
}

impl ViewerView {
    /// The wire word a button payload carries under `viewer_view`.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Rendered => "rendered",
            Self::Source => "source",
        }
    }

    /// The view a payload's `viewer_view` names, or `None` when it is absent or
    /// unknown — a card built before #781, or a control that never carried one.
    /// The caller then applies the default.
    pub(crate) fn from_payload(value: &serde_json::Value) -> Option<Self> {
        match value.get("viewer_view")?.as_str()? {
            "rendered" => Some(Self::Rendered),
            "source" => Some(Self::Source),
            _ => None,
        }
    }
}

/// The whole-bytes lane a **File Viewer** card shows (ADR-0083 §5): what the
/// file is and where its bytes went. Rendered as the card's tracking line
/// (`📎 name · mime · size · 已内嵌` / `· 已发送为文件消息` / `· 未发送` or an
/// ambiguous-send status) and, for
/// an embedded image, the `img` element. Named so a file past Feishu's 30MB cap
/// — which is never read — can still carry its real size and the 未发送 state.
#[derive(Clone)]
pub(crate) struct ViewerFileLane {
    pub(crate) mime: String,
    pub(crate) name: String,
    pub(crate) size: u64,
    pub(crate) delivery: FileDelivery,
    /// Identity of the bytes this lane actually names, for stateless refreshes.
    pub(crate) content_identity: Option<u64>,
    /// An image already embedded before a later file transfer. It remains on
    /// the viewer while `delivery` records the additional File Message.
    pub(crate) embedded_image_key: Option<String>,
    /// The Rich Text Message carrying a structural overflow, when one landed.
    /// This id is carried by every viewer control instead of process-local state.
    pub(crate) rich_message_id: Option<String>,
    /// A refresh of the carried Rich Text Message failed without replacing it.
    pub(crate) refresh_failed: bool,
}

/// Why a preview cannot ride the card (ADR-0083 §5, #741): the RENDERED
/// structure — element/row counts, never byte size — past what a card
/// holds. A large single code block that fits the budget is none of these and
/// stays on the card.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum StructuralOverflow {
    /// A delimited preview past the card's row budget: more body rows than
    /// [`MAX_TABLE_ROWS`].
    TableOverBudget {
        /// Markdown tables the preview renders (always one: a single-file
        /// preview renders a single markdown table, so the card's five-table
        /// cap is unreachable here — the card-level sanitizer still enforces
        /// it across a card's elements).
        tables: usize,
        /// Body rows the preview's table carries.
        rows: usize,
    },
}

/// Detect whether a preview the card would render structurally overflows it
/// (#741, ADR-0083 §5): branch on the RENDERED shape — tables and rows for
/// delimited text — never on byte size. Text is always pageable, including a
/// minified one-line file (#740). `None` when the preview fits the card's
/// structural limits. The byte lanes ([`ViewerKind::Image`],
/// [`ViewerKind::Binary`], [`ViewerKind::TextTooLarge`]) never take this lane.
pub(crate) fn detect_structural_overflow(
    kind: ViewerKind,
    ext: Option<&str>,
    text: &str,
) -> Option<StructuralOverflow> {
    match kind {
        ViewerKind::Text => None,
        ViewerKind::Delimited => {
            let delim = delim_for(ext);
            let mut records = delimited_records(text, delim);
            // No records at all: no table renders (the card fences the bytes),
            // so the preview is one fenced block — the text rule.
            records.next()?;
            let mut rows = 0usize;
            for _ in records {
                rows += 1;
                // Past the row cap the verdict is settled: stop pulling, so a
                // file of millions of rows costs this decision a bounded
                // prefix, never the whole file.
                if rows > MAX_TABLE_ROWS {
                    break;
                }
            }
            // Only the row cap can fire here: a single-file preview renders a
            // single markdown table, so the card's five-table cap is
            // unreachable from this lane (no second table can ever render).
            (rows > MAX_TABLE_ROWS).then_some(StructuralOverflow::TableOverBudget { tables: 1, rows })
        }
        ViewerKind::Image | ViewerKind::Binary | ViewerKind::TextTooLarge => None,
    }
}

/// The delimiter one delimited-text preview parses with: tab for `.tsv`,
/// comma otherwise.
fn delim_for(ext: Option<&str>) -> char {
    if ext.map(str::to_ascii_lowercase).as_deref() == Some("tsv") {
        '\t'
    } else {
        ','
    }
}

/// The Rich Text Message body for a structurally-overflowing preview (#741):
/// the content intact — the full fenced block for text (with its language
/// hint), the full markdown table for delimited text (every row, unclipped).
/// `None` when that body would exceed the documented 30 KB message-body cap
/// ([`FEISHU_CARD_LIMIT_BYTES`], the card limit this lane sizes itself by):
/// such content does NOT take this lane — it goes to the File Message lane,
/// with the card saying so. The shared cap is the documented card limit, not
/// a measured `post` limit — no `post` body was ever sized against the live
/// platform here — so this lane treats it as the budget, not a proven fact.
/// `None` for the byte lanes, which never take this lane.
pub(crate) fn rich_post_md(kind: ViewerKind, ext: Option<&str>, text: &str) -> Option<String> {
    match kind {
        ViewerKind::Text => {
            // Byte length lower-bounds the serialized body (JSON escaping only
            // expands), so a preview past the cap is decided with no build.
            if text.len() > FEISHU_CARD_LIMIT_BYTES {
                return None;
            }
            let md = fenced_code(text, Some(language_token(ext)));
            (serialized_len(&md) + 128 <= FEISHU_CARD_LIMIT_BYTES).then_some(md)
        }
        ViewerKind::Delimited => full_delimited_table(text, delim_for(ext)),
        ViewerKind::Image | ViewerKind::Binary | ViewerKind::TextTooLarge => None,
    }
}

/// The `post` message content carrying `md` as its one rich-text element —
/// the shape the generic reply path sends as `msg_type: "post"` (the same
/// single-`md` envelope cc-connect's card-overflow fallback uses).
pub(crate) fn rich_post_content(md: &str) -> serde_json::Value {
    json!({
        "zh_cn": {
            "content": [[{ "tag": "md", "text": md }]],
        },
    })
}

/// A delimited-text preview as one WHOLE markdown table for the Rich Text
/// Message lane (#741): the first record is the header, the rest the body —
/// every row, every column, no clipping — because the lane carries the content
/// intact or not at all. `None` when the text holds no records, or when the
/// table would exceed the documented 30 KB body cap
/// ([`FEISHU_CARD_LIMIT_BYTES`], the card limit this lane sizes itself by —
/// asserted from the documented limit, never measured against a live `post`
/// send): the build aborts past the cap, so a file of millions of rows costs
/// a bounded prefix, never the whole file (the File Message lane owns what
/// does not fit here).
///
/// Cells keep their structural validity: a `|` cannot split the row and an
/// embedded newline stays on one markdown line — the same validity the card's
/// own [`table_row`] keeps, without its budgets.
fn full_delimited_table(text: &str, delim: char) -> Option<String> {
    let mut records = full_delimited_records(text, delim);
    let header = records.next()?;
    if records.overflowed() {
        return None;
    }
    let mut lines = vec![full_table_row(&header)];
    lines.push(full_table_row(&vec!["---".to_string(); header.len().max(1)]));
    let mut used = lines.iter().map(|line| serialized_len(line) + 8).sum::<usize>();
    if used > FEISHU_CARD_LIMIT_BYTES {
        return None;
    }
    while let Some(row) = records.next() {
        if records.overflowed() {
            return None;
        }
        let line = full_table_row(&row);
        used += serialized_len(&line) + 8;
        if used > FEISHU_CARD_LIMIT_BYTES {
            return None;
        }
        lines.push(line);
    }
    let table = lines.join("\n");
    (serialized_len(&table) + 128 <= FEISHU_CARD_LIMIT_BYTES).then_some(table)
}

/// One markdown table row for the Rich Text Message lane: every column kept, a
/// `|` inside a cell escaped so it cannot split the row, a newline inside a
/// cell flattened so the row stays on one markdown line — the same validity
/// the card's own [`table_row`] keeps, without its budgets.
fn full_table_row(cells: &[String]) -> String {
    let shown: Vec<String> = cells
        .iter()
        .map(|cell| cell.replace(['\n', '\r'], " ").replace('|', "\\|"))
        .collect();
    format!("| {} |", shown.join(" | "))
}

/// What a file's extension declares: `.csv`/`.tsv` are delimited text,
/// everything else is text (the magic-byte lanes are #739's).
pub(crate) fn kind_for_extension(ext: Option<&str>) -> ViewerKind {
    match ext.map(str::to_ascii_lowercase).as_deref() {
        Some("csv" | "tsv") => ViewerKind::Delimited,
        _ => ViewerKind::Text,
    }
}

/// The columns one delimited-text preview renders. A table wider than this
/// spends the card's budget on a row nobody reads; the extra columns are
/// dropped with the truncation note (the structural-overflow lane is #741's).
const MAX_PREVIEW_COLUMNS: usize = 20;

/// The most characters one table CELL renders. A valid CSV with a single ~30 KB
/// field would otherwise spend the whole card's JSON budget on one cell and get
/// the card rejected; a longer cell is clipped (and the clip is reported). The
/// budget covers the sanitizer's `<` expansion (five bytes per `<`), so
/// `MAX_PREVIEW_COLUMNS` worst-case cells plus the rows still fit.
const MAX_CELL_CHARS: usize = 120;

/// The NOMINAL card-JSON share one preview may spend (#772): the naming block,
/// the trailing note and the button row need room, and the whole card must stay
/// under [`MAX_CARD_JSON_CHARS`] or Feishu rejects it outright.
///
/// The reserve is a constant but the frame around the preview is not: the
/// resolved path is repeated, JSON-escaped, in the naming block, the
/// 「📂 所在目录」 payload and the transfer payloads (plus the pager's own
/// carried copy once a preview pages), so a long path can outgrow any fixed
/// reserve. [`build_viewer_card`] therefore prices the frame this card actually
/// renders and re-cuts the preview only when that frame cannot hold what it
/// emits; a card whose frame fits is rendered once, at this exact budget.
const PREVIEW_JSON_BUDGET: usize = MAX_CARD_JSON_CHARS - 4_000;

/// The least preview share worth cutting to: a frame so large that less than
/// this is left cannot host a useful preview, and splitting the text down to
/// this floor keeps one pathological card from spending an allocation per
/// character. Such a frame is several copies of a path at the platform's own
/// limit; the card is marginal either way.
const MIN_PREVIEW_JSON_BUDGET: usize = 512;

/// The margin one re-cut leaves for the preview element's wrapper, a cut note
/// that appears only at the tighter budget, and the payload's page digits
/// growing between page 1 (the frame is measured there) and a later page.
const PREVIEW_BUDGET_MARGIN: usize = 512;

/// What one render of the viewer card spent, so the build can price the frame
/// around its preview (#772).
struct ViewerRender {
    card: serde_json::Value,
    /// The card's serialized JSON length.
    len: usize,
    /// Serialized bytes of the element(s) that ARE the budgeted preview (array
    /// separators included).
    preview_bytes: usize,
    /// Serialized bytes of the pager element, when this preview paged.
    pager_bytes: usize,
}

impl ViewerRender {
    /// Whether this preview answers to [`PREVIEW_JSON_BUDGET`] at all: the text
    /// and delimited arms do, while an embedded image, a lane line or a
    /// landed-overflow card has no budgeted element to re-cut.
    fn shrinkable(&self) -> bool {
        self.preview_bytes > 0
    }

    /// The bytes this render spends around the preview: the naming block, the
    /// notes, the lane line, the header and the button payloads — everything a
    /// long resolved path is repeated in.
    fn frame_bytes(&self) -> usize {
        self.len.saturating_sub(self.preview_bytes + self.pager_bytes)
    }
}

/// How a delimited preview was cut to fit the card, so its note names the rows,
/// columns and budget limits that actually affected the rendered table
/// (ADR-0083 §6).
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
struct TableCut {
    /// Body rows present in the rendered table (not including its header).
    rows_shown: usize,
    /// At least one body row was omitted.
    rows_dropped: bool,
    /// At least one rendered row/header had columns beyond the preview cap.
    columns_dropped: bool,
    /// A row did not fit the remaining card JSON budget.
    budget_limited: bool,
    /// Cells longer than [`MAX_CELL_CHARS`] were clipped.
    cells: bool,
}

/// Everything the viewer card renders.
#[derive(Clone)]
pub(crate) struct ViewerCard<'a> {
    /// The **resolved** absolute path (never the typed spelling).
    pub(crate) path: &'a str,
    /// The directory the current Session uses as its path scope, when known.
    pub(crate) session_dir: Option<&'a str>,
    /// The file's byte size.
    pub(crate) size: u64,
    /// What the viewer decided the bytes are.
    pub(crate) kind: ViewerKind,
    /// The extension (without the dot), as the path spells it.
    pub(crate) ext: Option<&'a str>,
    /// The preview's text: the bytes read, already bounded by the read cap.
    pub(crate) text: &'a str,
    /// Stable process-local identity for this exact File Content snapshot,
    /// carried by re-read and transfer controls to rotate deliver-once state.
    pub(crate) content_identity: Option<u64>,
    /// Whether the card layer already dropped preview content (the card budget
    /// cut it). A file past the preview read cap is never previewed at all, so
    /// it takes the File Message lane rather than being truncated here.
    pub(crate) truncated: bool,
    /// The 1-based page of the paged preview this card shows (#740, ADR-0083
    /// §6): a preview longer than one card holds pages by lines through the
    /// shared pager — the text lane, and a delimited file with no rows — and a
    /// flip rebuilds the card at the payload's page; the viewer keeps no
    /// per-card state, so a rebuild from a flipped page renders the same window
    /// (ADR-0052). `1` on open; the builder clamps it into `[1, total_pages]`.
    /// Ignored by a kind with no paged preview.
    pub(crate) page: usize,
    /// Which markdown rendering to show (#781): `None` is the default — the
    /// SOURCE view — and `Some(Rendered)` is the reader asking for the rendered
    /// text, which is shown only when it fits the card. Ignored by every preview
    /// that is not a markdown document.
    pub(crate) view: Option<ViewerView>,
    /// The browse listing this viewer was opened from, when it was (ADR-0083
    /// §3): renders 「← 返回目录」 carrying that state. `None` for `/cat`.
    pub(crate) return_to: Option<BrowseView<'a>>,
    /// The whole-bytes lane this card shows (ADR-0083 §5), when it has one: the
    /// tracking line and, for an embedded image, the `img` element. `None` for a
    /// text preview that took no lane on open (its 「发为文件」 transfer still
    /// works — the click carries the path).
    pub(crate) lane: Option<ViewerFileLane>,
    /// The preview went out as its own message and LANDED (#741): a
    /// structurally overflowing preview rides the Rich Text Message lane (or
    /// the File Message lane past the post cap), so the card carries NO
    /// preview elements or truncation note. Only a File Message carries the
    /// original bytes; Rich Text is a rendered preview and keeps 「发为文件」.
    /// A whole-bytes lane for an image or binary likewise records where its
    /// content went; an embedded image remains visible and keeps the explicit
    /// File Message action. `false` whenever a required
    /// lane did not land: a structural overflow then keeps its truncated
    /// preview, honest cut note and rescue button, with the tracking line
    /// stating the content was not delivered.
    pub(crate) overflowed: bool,
    /// A one-line notice rendered where the tracking line would be, when a
    /// rebuild discovered the file changed under it: a pager flip drops the
    /// payload's stale lane and says so instead of reporting `未发送` for a
    /// transfer this pass never attempted (see
    /// [`PAGE_CONTENT_CHANGED_NOTE`]). `None` on every ordinary card.
    pub(crate) notice: Option<&'a str>,
}

/// What a pager flip says when the file no longer matches the snapshot the
/// clicked payload carried (its MIME, size or content identity moved).
///
/// A flip is navigation, not a re-read (#740), so it delivers nothing — but
/// `未发送` would describe a transfer that never happened. The notice names the
/// one control that rebuilds through the real lane decision.
pub(crate) const PAGE_CONTENT_CHANGED_NOTE: &str = "⚠️ 文件在打开后已变化；点「🔄 重新读取」查看最新内容。";

/// Build the File Viewer card (ADR-0083 §3).
///
/// The fixed preview reserve ([`PREVIEW_JSON_BUDGET`]) assumes the frame
/// around the preview fits in 4,000 chars, which a long path disproves: it is
/// repeated in the naming block and every button payload, so an at-budget
/// preview on such a path built a card past [`MAX_CARD_JSON_CHARS`] that Feishu
/// rejected outright (#772). The build therefore prices the frame the card
/// actually renders — everything except the preview element and the pager —
/// and re-cuts the preview only when that frame cannot hold what it emits. A
/// card whose frame fits renders exactly as it always did, at the nominal
/// budget, once.
pub(crate) fn build_viewer_card(thread_key: &ThreadKey, view: ViewerCard<'_>) -> serde_json::Value {
    let nominal = build_viewer_card_with_budget(thread_key, &view, PREVIEW_JSON_BUDGET);
    // A lane with no budgeted preview element (an embedded image, a tracking
    // line, a landed overflow, a delimited file with no rows) has nothing a
    // re-cut could shrink; its frame is the whole card.
    if !nominal.shrinkable() {
        return nominal.card;
    }
    // The frame must be measured on page 1 whatever page is being read: the
    // budget derived from it decides the line windows, and a budget that moved
    // with the page would re-page every flip (a flip must rebuild the same
    // windows — [`ViewerCard::page`], ADR-0052). Only the button payloads' page
    // digits differ between pages, and the margin absorbs those.
    let page_one;
    let measured = if view.page == 1 {
        &nominal
    } else {
        let mut first = view.clone();
        first.page = 1;
        page_one = build_viewer_card_with_budget(thread_key, &first, PREVIEW_JSON_BUDGET);
        &page_one
    };
    // Everything the card spends around the preview. A measured pager is the
    // page-1 pager; [`pager_bound`] covers any flip's digits.
    let frame = measured.frame_bytes();
    if measured.pager_bytes == 0 {
        // A whole preview is ONE page-independent element: nothing can flip, so
        // the requested card — not the page-1 probe — is the whole story. Only
        // a card over the limit is re-cut, and then (text lanes) it pages, so
        // the tighter budget reserves a pager below.
        if nominal.len <= MAX_CARD_JSON_CHARS {
            return nominal.card;
        }
    } else if frame + PREVIEW_JSON_BUDGET + pager_bound(thread_key, &view) <= MAX_CARD_JSON_CHARS {
        // The preview already pages, so every page's block is bounded by the
        // nominal budget; the pager is the one extra element a page adds, and
        // the worst page — not this one — is what must fit.
        return nominal.card;
    }
    let pager = if measured.pager_bytes > 0
        || view.kind == ViewerKind::Text
        || (view.kind == ViewerKind::Delimited
            && delimited_table(view.text, delim_for(view.ext), 0).is_none())
    {
        pager_bound(thread_key, &view)
    } else {
        0
    };
    let computed = MAX_CARD_JSON_CHARS.saturating_sub(frame + pager + PREVIEW_BUDGET_MARGIN);
    let budget = computed.max(MIN_PREVIEW_JSON_BUDGET);
    let rebuilt = build_viewer_card_with_budget(thread_key, &view, budget);
    // A card build must never take the bot down with user data, so an
    // over-limit rebuild is a signal, not a panic. The arithmetic above is what
    // makes it unreachable for a budgeted preview; the floor and a delimited
    // table whose own header rows exceed the budget are the two known gaps.
    if rebuilt.len > MAX_CARD_JSON_CHARS
        && computed >= MIN_PREVIEW_JSON_BUDGET
        && rebuilt.preview_bytes <= budget
    {
        tracing::warn!(
            "viewer card over budget after re-cut: {} > {} (frame {frame}, pager {pager}, budget {budget})",
            rebuilt.len,
            MAX_CARD_JSON_CHARS
        );
    }
    rebuilt.card
}

/// The most bytes the shared pager can spend for this card: one copy of every
/// carried field, at the widest page/total/line numbers the preview can reach
/// (its own character count bounds every count, since a page holds at least one
/// character). The caller decides whether this card can page; `0` for a landed
/// overflow, which renders no preview at all.
fn pager_bound(thread_key: &ThreadKey, view: &ViewerCard<'_>) -> usize {
    if view.overflowed {
        return 0;
    }
    let carry = viewer_carry_fields(view);
    let extra: Vec<(&str, &str)> = carry.iter().map(|(key, value)| (*key, value.as_str())).collect();
    let count_bound = view.text.len().max(2);
    pager_element(
        "file",
        thread_key,
        "",
        None,
        count_bound,
        count_bound,
        count_bound,
        &extra,
    )
    .map(|pager| element_json_len(&pager))
    .unwrap_or(0)
}

/// [`build_viewer_card`]'s render at one preview budget, with the preview's own
/// spend reported so the caller can price the frame around it.
fn build_viewer_card_with_budget(
    thread_key: &ThreadKey,
    view: &ViewerCard<'_>,
    budget: usize,
) -> ViewerRender {
    // One markdown hygiene state per card build, so the table budget the
    // preview's own table spends is counted exactly once.
    let mut markdown = CardMarkdown::new();
    let mut elements: Vec<serde_json::Value> = Vec::new();
    let truncated = view.truncated;
    let mut clipped_cells = false;
    let mut table_cut = None;
    let mut preview_bytes = 0usize;
    let mut pager_bytes = 0usize;

    elements.push(json!({
        "tag": "markdown",
        "content": markdown.clean(&naming_block(view)),
    }));

    // The markdown view (#781), decided ONCE for the whole card so the preview
    // element and the button row can never disagree. The measure is the
    // sanitizer's OWN output: `clean` wraps an over-limit table in a fence sized
    // to that table's longest backtick run, so measuring the raw text would
    // under-count exactly the file that must fall back to source. The preview is
    // this card's only table-bearing element, so the shared instance's budget is
    // the card's either way.
    let rendered_body = is_markdown_document(view)
        .then(|| markdown.clean(view.text))
        .filter(|body| serialized_len(body) + 128 <= budget);
    // The card OPENS on the source view (#781): the rendered text is one tap
    // away, and a long document rendered whole floods a phone screen — the
    // owner's own read of the first cut, on a real device. `view` records the
    // reader's explicit choice, so `Some(Rendered)` is the only path to the
    // render; `None` and `Some(Source)` both mean the source.
    let shown_rendered = rendered_body.is_some() && matches!(view.view, Some(ViewerView::Rendered));
    // The toggle offers the view the reader is NOT looking at, and only when the
    // render fits ([`rendered_body`] is `None` otherwise). One decision, so the
    // element the card emits and the button it offers cannot disagree.
    let view_toggle = rendered_body.is_some().then_some(if shown_rendered {
        ViewerView::Source
    } else {
        ViewerView::Rendered
    });

    // The control row leads the preview (#1261): Feishu folds a tall card on
    // PC, so buttons after a long preview sit below the fold.
    elements.push(viewer_buttons(thread_key, view, view_toggle));

    // A LANDED overflow preview went out as its own message (#741): the card
    // carries no preview, no truncation note and no rescue delivery — the
    // tracking line below says where the content went. A preview the lane did
    // NOT deliver keeps all three, so the content stays reachable on the card.
    if !view.overflowed {
        match view.kind {
            // An image the open lane embedded: the `img` element IS the preview.
            // An image Feishu would not embed (past its caps) has no element — its
            // tracking line below says it went out as a File Message instead.
            ViewerKind::Image => {
                if let Some(lane) = &view.lane {
                    let image_key = lane.embedded_image_key.as_deref().or(match &lane.delivery {
                        FileDelivery::Embedded { image_key } => Some(image_key.as_str()),
                        _ => None,
                    });
                    if let Some(image_key) = image_key {
                        elements.push(file_image_element(image_key, &lane.name));
                    }
                }
            }
            // No preview: the bytes went out (or could not) as a File Message, and
            // the tracking line below is the whole card body.
            ViewerKind::Binary | ViewerKind::TextTooLarge => {}
            ViewerKind::Delimited => {
                match delimited_table(view.text, delim_for(view.ext), budget) {
                    Some((table, cut)) => {
                        clipped_cells = cut.cells;
                        table_cut = Some(cut);
                        preview_bytes = push_preview_element(
                            &mut elements,
                            json!({
                                "tag": "markdown",
                                "content": markdown.clean(&table),
                            }),
                        );
                    }
                    // A delimited file with no rows (whitespace only) has no table
                    // to render: show the bytes in a block rather than invent one,
                    // held to the same preview budget as the text lane (#772) —
                    // past it the block pages rather than shipping a card Feishu
                    // rejects.
                    None => {
                        let block = fenced_code(view.text, Some(PLAIN_TEXT));
                        if serialized_len(&block) + 128 <= budget {
                            preview_bytes = push_preview_element(
                                &mut elements,
                                json!({
                                    "tag": "markdown",
                                    "content": markdown.clean(&block),
                                }),
                            );
                        } else {
                            (preview_bytes, pager_bytes) = push_text_page(
                                &mut elements,
                                &mut markdown,
                                thread_key,
                                view,
                                PLAIN_TEXT,
                                budget,
                            );
                        }
                    }
                }
            }
            ViewerKind::Text => {
                // A markdown document still opens on its SOURCE (#781); the
                // RENDERED text is shown only when the reader asked for it AND
                // the sanitized body fits the card.
                let rendered = match (rendered_body, view.view) {
                    (Some(body), Some(ViewerView::Rendered)) => Some(body),
                    _ => None,
                };
                if let Some(body) = rendered {
                    preview_bytes = push_preview_element(
                        &mut elements,
                        json!({
                            "tag": "markdown",
                            "content": body,
                        }),
                    );
                } else {
                    let lang = language_token(view.ext);
                    // ONE fenced block when it fits the card's preview budget — a
                    // text preview is never cut per element, so a line is never
                    // split and the fence never appears twice. The budget is
                    // cola's own card-JSON share, not a Feishu per-element cap, so
                    // a single large block is exactly what the paged path already
                    // renders per page.
                    let block = fenced_code(view.text, Some(lang));
                    if serialized_len(&block) + 128 <= budget {
                        preview_bytes = push_preview_element(
                            &mut elements,
                            json!({
                                "tag": "markdown",
                                "content": markdown.clean(&block),
                            }),
                        );
                    } else {
                        // Past it, the shared pager windows the preview by LINES
                        // (#740): the budget decides only THAT it pages, never
                        // what the reader sees.
                        (preview_bytes, pager_bytes) =
                            push_text_page(&mut elements, &mut markdown, thread_key, view, lang, budget);
                    }
                }
            }
        }
    }

    if !view.overflowed {
        if truncated {
            elements.push(json!({
                "tag": "markdown",
                "content": "_（内容过长，预览已截断）_",
            }));
        }
        if let Some(cut) = table_cut.filter(|cut| cut.rows_dropped || cut.columns_dropped) {
            elements.push(json!({
                "tag": "markdown",
                "content": markdown.clean(&table_cut_note(cut)),
            }));
        }
        if clipped_cells {
            elements.push(json!({
                "tag": "markdown",
                "content": format!("_（过长的单元格已截断，每格最多 {MAX_CELL_CHARS} 字）_"),
            }));
        }
    }

    // A rebuild that found the file changed under it states that where the
    // tracking line would be: it delivered nothing this pass, so the lane it
    // dropped must not resurface as `未发送`.
    if let Some(notice) = view.notice {
        elements.push(json!({
            "tag": "markdown",
            "content": markdown.clean(notice),
        }));
    }

    // The whole-bytes lane's tracking line: names the file and says where its
    // bytes went — 已内嵌 (an image in this card), 已发送为文件消息 (one File
    // Message), 已发送为富文本消息 (one Rich Text Message, #741), or 未发送
    // (past Feishu's 30MB cap, or a failed upload/send).
    if let Some(lane) = &view.lane {
        elements.push(json!({
            "tag": "markdown",
            "content": markdown.clean(&lane_line(lane)),
        }));
    }

    let card = card_shell(&format!("📄 {}", file_name(view.path)), "blue", elements);
    let len = card.to_string().len();
    ViewerRender {
        card,
        len,
        preview_bytes,
        pager_bytes,
    }
}

/// One element's serialized bytes, its array separator included — the unit the
/// build measures the preview and the frame in (#772).
fn element_json_len(element: &serde_json::Value) -> usize {
    serde_json::to_string(element)
        .map(|json| json.len() + 1)
        .unwrap_or(0)
}

/// Push one preview element and report its [`element_json_len`], so the build
/// can subtract the preview from the assembled card and price the frame that is
/// left (#772).
fn push_preview_element(elements: &mut Vec<serde_json::Value>, element: serde_json::Value) -> usize {
    let bytes = element_json_len(&element);
    elements.push(element);
    bytes
}

/// The paged preview (#740, ADR-0083 §6): the requested 1-based page's
/// window of whole lines as one fenced block, plus the shared pager — whose
/// buttons carry the file's path, the TARGET page and (when opened from one)
/// the browse listing's whole state, so a flip rebuilds the same window with
/// the way back intact (ADR-0052's statelessness). Used by the text lane and by
/// a delimited file with no rows (which has no table to show). The pager
/// reports the preview's TRUE line total, so a reader knows what they are not
/// seeing. A preview that fits one card never reaches here, so a single-page
/// preview renders no pager.
fn push_text_page(
    elements: &mut Vec<serde_json::Value>,
    markdown: &mut CardMarkdown,
    thread_key: &ThreadKey,
    view: &ViewerCard<'_>,
    lang: &str,
    budget: usize,
) -> (usize, usize) {
    let pages = paginate_text(view.text, lang, budget);
    let total_pages = pages.windows.len().max(1);
    let page = view.page.clamp(1, total_pages);
    let (start, end) = pages.windows.get(page - 1).copied().unwrap_or((0, 0));
    let mut window_text = String::new();
    for segment in pages.segments.get(start..end).unwrap_or(&[]) {
        if !window_text.is_empty() {
            window_text.push('\n');
        }
        match segment {
            PageSegment::Line(index) => window_text.push_str(pages.lines[*index]),
            PageSegment::Piece(piece) => window_text.push_str(piece),
        }
    }
    // The pager rides with the control row, ahead of the preview (#1261), so a
    // tall page cannot fold it out of reach on PC.
    // The pager's extra fields are the same stateless carriage every viewer
    // rebuild control carries ([`viewer_carry_fields`]), strings only because
    // the shared pager holds string callback fields.
    let carry = viewer_carry_fields(view);
    let extra: Vec<(&str, &str)> = carry.iter().map(|(key, value)| (*key, value.as_str())).collect();
    let pager_bytes = pager_element(
        "file",
        thread_key,
        "",
        None,
        page,
        total_pages,
        pages.lines.len(),
        &extra,
    )
    .map(|pager| push_preview_element(elements, pager))
    .unwrap_or(0);
    let block = fenced_code(&window_text, Some(lang));
    let preview_bytes = push_preview_element(
        elements,
        json!({
            "tag": "markdown",
            "content": markdown.clean(&block),
        }),
    );
    (preview_bytes, pager_bytes)
}

/// The stateless state EVERY viewer rebuild control carries (#740, #781): the
/// resolved path, the Session's path scope, the browse listing to return to,
/// the snapshot's identity and the whole-bytes lane — so a rebuild from any
/// control (a page flip, the markdown view toggle) renders the same card with
/// its way back and its completed transfer intact (ADR-0052). The view itself
/// rides along when the reader set one explicitly ([`ViewerView`]): a card the
/// default already renders as source stays on the default, while an explicit
/// 「查看源码」 survives a flip. `page` is deliberately absent — it is the
/// control's own axis, not carried state.
fn viewer_carry_fields(view: &ViewerCard<'_>) -> Vec<(&'static str, String)> {
    let mut fields: Vec<(&'static str, String)> = vec![("path", view.path.to_string())];
    if let Some(identity) = view.content_identity {
        fields.push(("viewer_file_identity", identity.to_string()));
    }
    if let Some(session_dir) = view.session_dir {
        fields.push(("session_dir", session_dir.to_string()));
    }
    if let Some(listing) = view.return_to {
        fields.push(("return_dir", listing.dir.to_string()));
        fields.push((
            "return_show_hidden",
            if listing.show_hidden { "true" } else { "false" }.to_string(),
        ));
        fields.push(("return_keyword", listing.keyword.to_string()));
        fields.push(("return_page", listing.page.to_string()));
    }
    if let Some(viewer_view) = view.view {
        fields.push(("viewer_view", viewer_view.as_str().to_string()));
    }
    if let Some(lane) = view.lane.as_ref() {
        let delivery = match &lane.delivery {
            FileDelivery::Unresolved => "unresolved",
            FileDelivery::Embedded { .. } => "embedded",
            FileDelivery::SentAsFile => "sent_as_file",
            FileDelivery::FileSendOutcomeUnknown => "file_send_outcome_unknown",
            FileDelivery::SentAsRichText => "sent_as_rich_text",
            FileDelivery::Undelivered => "undelivered",
        };
        fields.extend([
            ("viewer_lane_mime", lane.mime.clone()),
            ("viewer_lane_name", lane.name.clone()),
            ("viewer_lane_size", lane.size.to_string()),
            ("viewer_lane_delivery", delivery.to_string()),
            (
                "viewer_lane_refresh_failed",
                if lane.refresh_failed { "true" } else { "false" }.to_string(),
            ),
        ]);
        if let Some(image_key) = lane.embedded_image_key.as_deref().or(match &lane.delivery {
            FileDelivery::Embedded { image_key } => Some(image_key.as_str()),
            _ => None,
        }) {
            fields.push(("viewer_lane_image_key", image_key.to_string()));
        }
        if let Some(message_id) = lane.rich_message_id.as_deref() {
            fields.push(("viewer_lane_rich_message_id", message_id.to_string()));
        }
        if let Some(identity) = lane.content_identity {
            fields.push(("viewer_lane_content_identity", identity.to_string()));
        }
    }
    fields
}

/// A line-windowed text preview: `lines` are the preview's TRUE lines (what
/// the pager reports the total of), `segments` are what packs into windows —
/// whole lines, except a line that alone outgrows a page contributes its
/// char-split pieces — and `windows` are the `(start, end)` SEGMENT ranges the
/// pager flips through, each rendering as one fenced block within the build
/// pass's preview budget.
struct TextPages<'a> {
    lines: Vec<&'a str>,
    segments: Vec<PageSegment>,
    windows: Vec<(usize, usize)>,
}

/// One packable segment of a text preview: a whole line by index, or one
/// char-split piece of an overlong line.
enum PageSegment {
    Line(usize),
    Piece(String),
}

impl PageSegment {
    /// The segment's serialized cost, longest backtick run and line count —
    /// what the packer accumulates.
    fn measure(&self, lines: &[&str]) -> (usize, usize, usize) {
        let text = match self {
            PageSegment::Line(index) => lines[*index],
            PageSegment::Piece(piece) => piece,
        };
        (serialized_len(text), line_tick_run(text), 1)
    }
}

/// Split a text preview into line windows for the pager (#740): whole lines
/// packed greedily so each window's fenced block fits `budget` — the card's
/// preview share for this build pass (#772) — a line that alone outgrows a page
/// (a minified one-liner) is char-split first, so every window still fits and no
/// card is ever rejected.
fn paginate_text<'a>(text: &'a str, lang: &str, budget: usize) -> TextPages<'a> {
    let lines: Vec<&str> = text.lines().collect();
    let mut segments: Vec<PageSegment> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let (cost, run, _) = PageSegment::Line(index).measure(&lines);
        if page_block_cost(cost, run, 1, lang) + 128 <= budget {
            segments.push(PageSegment::Line(index));
        } else {
            segments.extend(
                split_overlong_line(line, lang, budget)
                    .into_iter()
                    .map(PageSegment::Piece),
            );
        }
    }
    // Greedily pack segments; each window's cost is exact (see
    // `page_block_cost`), so a window never outgrows the page budget.
    let mut windows: Vec<(usize, usize)> = Vec::new();
    let mut start = 0usize;
    let mut sum = 0usize;
    let mut run = 0usize;
    let mut count = 0usize;
    for (index, segment) in segments.iter().enumerate() {
        let (cost, segment_run, segment_count) = segment.measure(&lines);
        if count > 0
            && page_block_cost(sum + cost, run.max(segment_run), count + segment_count, lang) + 128 > budget
        {
            windows.push((start, index));
            start = index;
            sum = 0;
            run = 0;
            count = 0;
        }
        sum += cost;
        run = run.max(segment_run);
        count += segment_count;
    }
    if start < segments.len() {
        windows.push((start, segments.len()));
    }
    TextPages {
        lines,
        segments,
        windows,
    }
}

/// The exact [`serialized_len`] of a fenced page block whose lines cost `sum`
/// serialized chars, carry longest backtick run `run` and number `n` — JSON
/// escaping is per-character, so joining lines is additive and a window is
/// measured without ever rebuilding its block. `lang` is the fence's language
/// token, whose bytes the head carries.
fn page_block_cost(sum: usize, run: usize, n: usize, lang: &str) -> usize {
    let fence_len = (run + 1).max(3);
    let head_len = fence_len + lang.len();
    head_len + fence_len + sum + 2 * (n + 1)
}

/// A line's longest backtick run — the page fence must outrun it, exactly as
/// [`fenced_code`] outruns its whole block's.
fn line_tick_run(line: &str) -> usize {
    let mut best = 0usize;
    let mut run = 0usize;
    for c in line.chars() {
        if c == '`' {
            run += 1;
            best = best.max(run);
        } else {
            run = 0;
        }
    }
    best
}

/// Split one overlong line — alone past a page's budget — into pieces that
/// each fit a page, halving on char boundaries and measuring exactly, so a
/// minified one-liner still pages instead of breaking the card.
fn split_overlong_line(line: &str, lang: &str, budget: usize) -> Vec<String> {
    let mut pieces = vec![line.to_string()];
    let mut index = 0;
    while index < pieces.len() {
        let fits = {
            let piece = &pieces[index];
            page_block_cost(serialized_len(piece), line_tick_run(piece), 1, lang) + 128 <= budget
        };
        if fits {
            index += 1;
            continue;
        }
        let piece = std::mem::take(&mut pieces[index]);
        let mid = char_mid(&piece);
        if mid == 0 || mid >= piece.len() {
            // A single character always fits a page — unreachable, but never
            // loop forever on it.
            pieces[index] = piece;
            index += 1;
            continue;
        }
        pieces[index] = piece[..mid].to_string();
        pieces.insert(index + 1, piece[mid..].to_string());
    }
    pieces
}

/// A mid-string char boundary for halving: half the bytes, floored to a
/// boundary so a char is never split.
fn char_mid(text: &str) -> usize {
    let mut mid = text.len() / 2;
    while mid > 0 && !text.is_char_boundary(mid) {
        mid -= 1;
    }
    mid
}

/// The file name the header shows: the path's last component.
fn file_name(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string())
}

/// The viewer's naming block (ADR-0083 §3): which file this is — the RESOLVED
/// path, its size and its type — so two similarly named files never look alike.
/// A text file too large to preview names that in the type itself, so a big
/// UTF-8 file is never read as 二进制.
fn naming_block(view: &ViewerCard<'_>) -> String {
    let type_label = match view.kind {
        ViewerKind::TextTooLarge => "文本（过大，未预览）".to_string(),
        kind => match view.ext {
            Some(ext) => format!("{}（.{ext}）", kind.label()),
            None => format!("{}（无扩展名）", kind.label()),
        },
    };
    format!(
        "**文件**：`{}`\n**大小**：{} · **类型**：{}",
        view.path,
        human_size(view.size),
        type_label,
    )
}

/// Whether a path spells an HTML page extension (#774, #778): `html`/`htm`,
/// case-insensitively. The extension never decides the KIND — CONTENT does
/// (§6) — and this is the one rule the viewer's page lane and a Tool Panel's
/// 「🌐 预览网页」 button share, so the two can never disagree about which
/// files are pages.
pub(crate) fn is_html_page_path(path: &str) -> bool {
    matches!(
        std::path::Path::new(path)
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("html" | "htm")
    )
}

/// Whether this viewer is an HTML page's lane (#774): its bytes are text — the
/// CONTENT decides that, as §6 requires — and the path spells an HTML
/// extension ([`is_html_page_path`]). The extension never decides the KIND; it
/// decides only which transfer the card leads with, because the page's rendered
/// preview exists solely in the client's File Message preview.
fn needs_html_page_lane(view: &ViewerCard<'_>) -> bool {
    matches!(view.kind, ViewerKind::Text | ViewerKind::TextTooLarge) && is_html_page_path(view.path)
}

/// Whether a path spells a markdown document (#781): `md`/`markdown`/`mark`,
/// case-insensitively — the three extensions Feishu's own import accepts (the
/// `markdown` code token's partners). Like [`is_html_page_path`], the extension
/// never decides the KIND (CONTENT does, §6): it decides only that the viewer
/// offers the file's rendered text beside its source.
pub(crate) fn is_markdown_path(path: &str) -> bool {
    matches!(
        std::path::Path::new(path)
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("md" | "markdown" | "mark")
    )
}

/// Whether this viewer shows a markdown DOCUMENT (#781): a text preview whose
/// path spells a markdown extension. The extension never decides the KIND (§6),
/// so a `.md`-named binary never qualifies; whether the card can RENDER it is
/// decided separately, from the sanitizer's own output.
fn is_markdown_document(view: &ViewerCard<'_>) -> bool {
    matches!(view.kind, ViewerKind::Text) && is_markdown_path(view.path)
}

/// Whether the file's own bytes already went out (or may have) as a File
/// Message — a timed-out send is not retried, because it may have landed and
/// Feishu cannot edit or retract it. A file past the upload cap deliberately
/// KEEPS its button (see the bridge test on the click path): the click reports
/// 未发送 on the card, and the viewer's size is a snapshot the click re-reads.
fn file_message_delivered(view: &ViewerCard<'_>) -> bool {
    matches!(
        view.lane.as_ref().map(|lane| &lane.delivery),
        Some(FileDelivery::SentAsFile | FileDelivery::FileSendOutcomeUnknown)
    )
}

/// One tracking line for the card's whole-bytes lane (ADR-0083 §5): `📎 name ·
/// mime · size` plus the shared delivery suffix, so the viewer spells a
/// delivered file exactly as a Tool Panel does (ADR-0076).
fn lane_line(lane: &ViewerFileLane) -> String {
    let base = format!("📎 {} · {} · {}", lane.name, lane.mime, human_size(lane.size));
    if lane.refresh_failed {
        return match lane.rich_message_id.as_deref() {
            Some(message_id) => format!("{base} · 富文本刷新失败；旧消息仍在 `{message_id}`"),
            None => format!("{base} · 刷新失败"),
        };
    }
    if matches!(lane.delivery, FileDelivery::SentAsRichText)
        && let Some(message_id) = lane.rich_message_id.as_deref()
    {
        return format!("{base} · 已发送为富文本消息（当前消息 `{message_id}`）");
    }
    match delivery_suffix(&lane.delivery) {
        Some(suffix) => format!("{base} · {suffix}"),
        None => base,
    }
}

/// The viewer's button row (ADR-0083 §3, §5): 「← 返回目录」 when opened from a
/// browse listing, otherwise 「📂 所在目录」, and the transfer unless the
/// preview already landed as its own message (`overflowed`): a landed preview
/// needs no rescue delivery, while a preview the lane did NOT deliver keeps
/// the button as its way out. The directory control carries the browse
/// handler's own payload shape ([`browse_view_value`]) so #742 only has to
/// pass the listing in; the transfer button carries the RESOLVED path the
/// click must upload, plus the browse listing's whole state so the card it
/// PATCHes back to can still carry 「← 返回目录」.
///
/// An HTML page's transfer LEADS the row and is named for what it buys
/// (#774): its File Message is the preview the card cannot be, so the one
/// action that shows the page must not sit after two navigation controls.
/// Same action, same payload — only the label and the order differ.
///
/// `view_toggle` is the markdown view toggle's target (#781), decided by the
/// card build so the button and the preview element cannot disagree: `None`
/// when the card offers no toggle.
fn viewer_buttons(
    thread_key: &ThreadKey,
    view: &ViewerCard<'_>,
    view_toggle: Option<ViewerView>,
) -> serde_json::Value {
    let page = needs_html_page_lane(view);
    let delivered = file_message_delivered(view);
    let mut columns = Vec::new();
    if page && !delivered {
        columns.push(button_column(SEND_AS_PAGE, transfer_value(thread_key, view)));
    }
    // A markdown file's view toggle leads the row too (#781): it is the card's
    // primary reading control — the one action that changes what the card SHOWS
    // rather than sending the file elsewhere.
    if let Some(target) = view_toggle {
        columns.push(button_column(
            view_toggle_label(target),
            view_toggle_value(thread_key, view, target),
        ));
    }
    columns.push(button_column("🔄 重新读取", reread_value(thread_key, view)));
    columns.extend(directory_columns(thread_key, view.path, view.return_to));
    if !delivered && !page {
        columns.push(button_column(SEND_AS_FILE, transfer_value(thread_key, view)));
    }
    button_row(columns)
}

/// A markdown view toggle's label (#781), each naming the view it switches TO —
/// so the button reads as what the reader is about to get, never as the state
/// they are already in.
fn view_toggle_label(target: ViewerView) -> &'static str {
    match target {
        ViewerView::Source => VIEW_SOURCE,
        ViewerView::Rendered => VIEW_RENDERED,
    }
}

/// The transfer button's label: the original bytes as one File Message.
const SEND_AS_FILE: &str = "发为文件";

/// The transfer button's label on an HTML page (#774): the same File Message,
/// named for the rendered page its client preview shows.
const SEND_AS_PAGE: &str = "🌐 预览网页";

/// The markdown view toggle's labels (#781): switch to the fenced source, and
/// back to the rendered text.
const VIEW_SOURCE: &str = "查看源码";
const VIEW_RENDERED: &str = "📖 渲染预览";

/// The stateless markdown view toggle (#781): the carriage every viewer rebuild
/// control shares ([`viewer_carry_fields`]) plus the TARGET view and the page
/// the reader is on — so a flip back to a paged source window lands where it
/// was. Routed through the pager's own bounded rebuild (`op: "view"` rides the
/// `op: "page"` path), so no second rebuild machinery exists.
fn view_toggle_value(thread_key: &ThreadKey, view: &ViewerCard<'_>, target: ViewerView) -> serde_json::Value {
    let mut value = json!({
        "action": "file",
        "op": "view",
        "chat_id": thread_key.chat_id,
        "thread_id": thread_key.thread_id,
        "page": view.page,
    });
    let carry = viewer_carry_fields(view);
    let fields: Vec<(&str, &str)> = carry.iter().map(|(key, value)| (*key, value.as_str())).collect();
    value = super::with_callback_field(value, &fields);
    // The target OVERWRITES the carried current view (a Set, not a race): this
    // button is the one control whose payload names the view it asks for.
    value["viewer_view"] = json!(target.as_str());
    value
}

/// The stateless re-read action (ADR-0052, ADR-0083 §9): the resolved file,
/// current viewer page, return-listing state and existing overflow message id.
/// The viewer's own Feishu message id is intentionally absent: the card is
/// built before Feishu returns that id, and `ws` supplies it as callback context.
fn reread_value(thread_key: &ThreadKey, view: &ViewerCard<'_>) -> serde_json::Value {
    let mut value = json!({
        "action": "file",
        "op": "reread",
        "path": view.path,
        "chat_id": thread_key.chat_id,
        "thread_id": thread_key.thread_id,
        "page": view.page,
    });
    if let Some(return_to) = view.return_to {
        value["return_dir"] = json!(return_to.dir);
        value["return_show_hidden"] = json!(return_to.show_hidden);
        value["return_keyword"] = json!(return_to.keyword);
        value["return_page"] = json!(return_to.page);
    }
    if let Some(session_dir) = view.session_dir {
        value["session_dir"] = json!(session_dir);
    }
    if let Some(identity) = view.content_identity {
        value["viewer_file_identity"] = json!(identity.to_string());
        if view
            .lane
            .as_ref()
            .is_some_and(|lane| matches!(lane.delivery, FileDelivery::SentAsFile))
        {
            value["viewer_sent_file_identity"] = json!(identity.to_string());
        } else if view
            .lane
            .as_ref()
            .is_some_and(|lane| matches!(lane.delivery, FileDelivery::FileSendOutcomeUnknown))
        {
            value["viewer_ambiguous_file_identity"] = json!(identity.to_string());
        }
    }
    if let Some(image_key) = view.lane.as_ref().and_then(|lane| {
        lane.embedded_image_key.as_deref().or(match &lane.delivery {
            FileDelivery::Embedded { image_key } => Some(image_key.as_str()),
            _ => None,
        })
    }) {
        value["viewer_embedded_image_key"] = json!(image_key);
    }
    if let Some(message_id) = view
        .lane
        .as_ref()
        .and_then(|lane| lane.rich_message_id.as_deref())
    {
        value["rich_message_id"] = json!(message_id);
    }
    // A re-read keeps the view the reader chose (#781) — an explicit
    // 「查看源码」 survives it, while a card on the default stays on it.
    if let Some(viewer_view) = view.view {
        value["viewer_view"] = json!(viewer_view.as_str());
    }
    value
}

/// The directory half of the viewer's button row (ADR-0083 §3): 「← 返回目录」
/// when the viewer replaced a browse listing, otherwise 「📂 所在目录」. Shared by the viewer card and
/// the failed-transfer card, which keeps the way back but carries no
/// 「发为文件」 (there is nothing left to send).
fn directory_columns(
    thread_key: &ThreadKey,
    path: &str,
    return_to: Option<BrowseView<'_>>,
) -> Vec<serde_json::Value> {
    let mut columns: Vec<serde_json::Value> = Vec::new();
    if let Some(return_to) = return_to {
        columns.push(button_column(
            "← 返回目录",
            browse_view_value(thread_key, "restore", return_to),
        ));
    } else if let Some(parent) = std::path::Path::new(path).parent() {
        let parent = parent.to_string_lossy().to_string();
        columns.push(button_column(
            "📂 所在目录",
            browse_view_value(
                thread_key,
                "go",
                BrowseView {
                    dir: &parent,
                    show_hidden: false,
                    keyword: "",
                    page: 1,
                },
            ),
        ));
    }
    columns
}

/// Recover the whole-bytes lane carried by a pager callback, so a stateless
/// page flip cannot erase the tracking line or re-enable a completed transfer.
pub(crate) fn lane_from_page_payload(value: &serde_json::Value) -> Option<ViewerFileLane> {
    let mime = value.get("viewer_lane_mime")?.as_str()?.to_string();
    let name = value.get("viewer_lane_name")?.as_str()?.to_string();
    let size = value.get("viewer_lane_size")?.as_str()?.parse().ok()?;
    let delivery = match value.get("viewer_lane_delivery")?.as_str()? {
        "unresolved" => super::tool_render::FileDelivery::Unresolved,
        "embedded" => super::tool_render::FileDelivery::Embedded {
            image_key: value.get("viewer_lane_image_key")?.as_str()?.to_string(),
        },
        "sent_as_file" => super::tool_render::FileDelivery::SentAsFile,
        "file_send_outcome_unknown" => super::tool_render::FileDelivery::FileSendOutcomeUnknown,
        "sent_as_rich_text" => super::tool_render::FileDelivery::SentAsRichText,
        "undelivered" => super::tool_render::FileDelivery::Undelivered,
        _ => return None,
    };
    Some(ViewerFileLane {
        mime,
        name,
        size,
        delivery,
        embedded_image_key: value
            .get("viewer_lane_image_key")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        rich_message_id: value
            .get("viewer_lane_rich_message_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        refresh_failed: value
            .get("viewer_lane_refresh_failed")
            .and_then(serde_json::Value::as_str)
            == Some("true"),
        content_identity: value
            .get("viewer_lane_content_identity")
            .and_then(serde_json::Value::as_str)
            .and_then(|identity| identity.parse().ok()),
    })
}

/// One column holding one button with the given callback payload.
fn button_column(label: &str, value: serde_json::Value) -> serde_json::Value {
    json!({
        "tag": "column",
        "width": "auto",
        "vertical_align": "center",
        "elements": [{
            "tag": "button",
            "type": "default",
            "text": { "tag": "plain_text", "content": label },
            "value": value,
        }],
    })
}

/// The card's button row: a wrapping column set of `columns`.
fn button_row(columns: Vec<serde_json::Value>) -> serde_json::Value {
    json!({
        "tag": "column_set",
        "flex_mode": "flow",
        "horizontal_spacing": "default",
        "columns": columns,
    })
}

/// The card a FAILED 「发为文件」 transfer PATCHes over the viewer (ADR-0083 §5):
/// the path is named, the outcome is stated in the card's own copy, and the way
/// back to the directory stays. It carries no preview and no 「发为文件」 — there
/// is nothing left to send. Used when the path vanished or became unreadable
/// between the viewer and the click, so the click's result lands on the card
/// instead of being dropped (finding #739 §4).
pub(crate) fn build_viewer_failure_card(
    thread_key: &ThreadKey,
    path: &str,
    line: &str,
    return_to: Option<BrowseView<'_>>,
) -> serde_json::Value {
    let mut markdown = CardMarkdown::new();
    let elements = vec![json!({
        "tag": "markdown",
        "content": markdown.clean(line),
    })];
    let columns = directory_columns(thread_key, path, return_to);
    let mut elements = elements;
    if !columns.is_empty() {
        elements.push(button_row(columns));
    }
    card_shell(&format!("📄 {}", file_name(path)), "blue", elements)
}

/// The 「发为文件」 button's payload (ADR-0083 §5): the **resolved** path the
/// click uploads, its Chat/Topic routing, and — when the viewer was opened from
/// a browse listing — that listing's whole state, so the transfer's card PATCH
/// can rebuild a card that still carries 「← 返回目录」 (ADR-0052's statelessness).
/// The click itself does NO transfer: it records the intent and acknowledges,
/// and a bounded, timed-out step performs the upload and the send off the
/// callback path (ADR-0078's 3 s budget).
fn transfer_value(thread_key: &ThreadKey, view: &ViewerCard<'_>) -> serde_json::Value {
    let mut value = json!({
        "action": "file",
        "op": "send",
        "path": view.path,
        "chat_id": thread_key.chat_id,
        "thread_id": thread_key.thread_id,
        // The viewer page the click came from, so the transfer's card PATCH
        // rebuilds the page the reader was on (#740).
        "page": view.page,
    });
    if let Some(return_to) = view.return_to {
        value["return_dir"] = json!(return_to.dir);
        value["return_show_hidden"] = json!(return_to.show_hidden);
        value["return_keyword"] = json!(return_to.keyword);
        value["return_page"] = json!(return_to.page);
    }
    if let Some(session_dir) = view.session_dir {
        value["session_dir"] = json!(session_dir);
    }
    if let Some(identity) = view.content_identity {
        value["viewer_file_identity"] = json!(identity.to_string());
    }
    if let Some(image_key) = view.lane.as_ref().and_then(|lane| {
        lane.embedded_image_key.as_deref().or(match &lane.delivery {
            super::tool_render::FileDelivery::Embedded { image_key } => Some(image_key.as_str()),
            _ => None,
        })
    }) {
        value["viewer_embedded_image_key"] = json!(image_key);
    }
    // The transfer does not erase an existing Rich Text Message: its id (and
    // a prior refresh failure) must ride the payload so the rebuilt card keeps
    // tracking it, and a later 重新读取 edits that message instead of posting
    // a duplicate (#744, Codex gate round 7). Strings, like the pager's own
    // lane carriage (`lane_from_page_payload`).
    if let Some(lane) = view.lane.as_ref() {
        if let Some(message_id) = lane.rich_message_id.as_deref() {
            value["viewer_lane_rich_message_id"] = json!(message_id);
        }
        if lane.refresh_failed {
            value["viewer_lane_refresh_failed"] = json!("true");
        }
    }
    // The transfer's card PATCH rebuilds the viewer it was clicked on: keep the
    // markdown view the reader chose (#781), like the page it keeps above.
    if let Some(viewer_view) = view.view {
        value["viewer_view"] = json!(viewer_view.as_str());
    }
    value
}

/// A delimited-text preview as one markdown table: the first record is the
/// header, the next the delimiter, the rest the body. `None` when the text has
/// no records at all; `Some((table, cut))` where `cut` says whether rows,
/// columns or long cells were dropped/clipped to keep the card valid.
///
/// Records are pulled LAZILY and the pull stops at the card's own caps (the row
/// cap and `budget`, this build pass's preview share), so a file of millions of
/// tiny rows is parsed only as far as the card needs — never materialized whole
/// (finding #739 §1, round 2).
fn delimited_table(text: &str, delim: char, budget: usize) -> Option<(String, TableCut)> {
    let mut records = delimited_records(text, delim);
    let header = records.next()?;
    let mut cut = TableCut {
        columns_dropped: header.len() > MAX_PREVIEW_COLUMNS,
        ..TableCut::default()
    };
    let mut lines: Vec<String> = Vec::new();
    let (header_line, header_clipped) = table_row(&header);
    cut.cells |= header_clipped;
    lines.push(header_line);
    lines.push(table_row(&vec!["---".to_string(); header.len().min(MAX_PREVIEW_COLUMNS)]).0);
    // The header and delimiter rows are the table's floor; the card budget is
    // then spent row by row, so a CSV of very wide rows can never outgrow it.
    let mut used = lines.iter().map(|line| serialized_len(line) + 8).sum::<usize>();
    for (body, row) in records.enumerate() {
        if body == MAX_TABLE_ROWS {
            cut.rows_dropped = true;
            break;
        }
        let (line, clipped) = table_row(&row);
        let cost = serialized_len(&line) + 8;
        if used + cost > budget {
            cut.rows_dropped = true;
            cut.budget_limited = true;
            break;
        }
        used += cost;
        lines.push(line);
        cut.rows_shown += 1;
        cut.columns_dropped |= row.len() > MAX_PREVIEW_COLUMNS;
        cut.cells |= clipped;
    }
    Some((lines.join("\n"), cut))
}

/// A truthful note for the delimited preview's actual cuts. The parser stops
/// as soon as the row cap or JSON budget is reached, so it never invents a
/// total for rows it deliberately did not scan.
fn table_cut_note(cut: TableCut) -> String {
    let mut details = vec![format!("显示 {} 行", cut.rows_shown)];
    if cut.rows_dropped {
        details.push(if cut.budget_limited {
            "预览预算不足，后续行未显示".to_string()
        } else {
            "达到行数上限，后续行未显示".to_string()
        });
    }
    if cut.columns_dropped {
        details.push(format!("超出前 {MAX_PREVIEW_COLUMNS} 列的列已省略"));
    }
    format!("_（{}）_", details.join("；"))
}

/// One markdown table row from its cells: extra columns past the cap drop, a
/// cell longer than [`MAX_CELL_CHARS`] is clipped (flagged in the second
/// return), and a `|` inside a cell is escaped so it cannot split the row. A
/// newline inside a cell (a quoted field may carry one) is flattened to a
/// space, which keeps the row on ONE markdown line.
fn table_row(cells: &[String]) -> (String, bool) {
    let mut clipped = false;
    let shown: Vec<String> = cells
        .iter()
        .take(MAX_PREVIEW_COLUMNS)
        .map(|cell| {
            let flattened = cell.replace(['\n', '\r'], " ");
            let (text, was_clipped) = clip_cell(&flattened);
            clipped |= was_clipped;
            text.replace('|', "\\|")
        })
        .collect();
    (format!("| {} |", shown.join(" | ")), clipped)
}

/// `cell` clipped to [`MAX_CELL_CHARS`] characters, with a trailing `…` when it
/// was cut (counted inside the budget) — never silently. Returns the text and
/// whether it was clipped.
fn clip_cell(cell: &str) -> (String, bool) {
    if cell.chars().count() <= MAX_CELL_CHARS {
        return (cell.to_string(), false);
    }
    let mut text: String = cell.chars().take(MAX_CELL_CHARS.saturating_sub(1)).collect();
    text.push('…');
    (text, true)
}

/// Parse delimited text into records of cells, RFC 4180-style: a `"`-opened
/// field may carry the delimiter, a doubled `""` for a literal quote, and
/// embedded NEWLINES — so `1,"first\nsecond"` is ONE record of two cells, never
/// two rows. A `"` that does not open a field is an ordinary character, so a
/// file that merely contains quotes still reads sensibly. A blank line carries
/// no record; a row of empty cells (a lone `,`) does.
///
/// The parse is LAZY and every record is bounded: `next` reads only as far as
/// the current record's end, and a record holds at most one cell past
/// [`MAX_PREVIEW_COLUMNS`] and one character past [`MAX_CELL_CHARS`] in each —
/// enough for the renderer to see the row was wide or the cell long. A caller
/// that stops pulling at the card's caps therefore never lets a whole file (or
/// one 30 KB field, or a million-column row) turn into allocations (finding
/// #739 §1, round 2).
fn delimited_records(text: &str, delim: char) -> DelimitedRecords<'_> {
    DelimitedRecords::new(text, delim, MAX_CELL_CHARS, MAX_PREVIEW_COLUMNS)
}

/// The rich-text parser has no preview cell/column caps. It keeps only a
/// body-sized prefix of a pathological cell or row so it can reject the post
/// lane without silently clipping or allocating an unbounded record.
fn full_delimited_records(text: &str, delim: char) -> DelimitedRecords<'_> {
    DelimitedRecords::new(text, delim, FEISHU_CARD_LIMIT_BYTES, FEISHU_CARD_LIMIT_BYTES)
}

#[cfg(test)]
thread_local! {
    /// Characters the delimited parser has pulled on the calling thread (tests
    /// only): [`delimited_table`] must stop pulling at the card's caps, and the
    /// renderer's own test needs to observe that from the CARD build, not just
    /// from the parser directly (finding #739 §1, round 2 — a regression that
    /// collected every record before rendering would otherwise pass). A
    /// thread-local keeps each test's build to itself.
    static DELIMITED_SCANNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The lazy parser behind [`delimited_records`]: it pulls characters from the
/// text on demand and yields one bounded record per `next`.
struct DelimitedRecords<'a> {
    chars: std::iter::Peekable<std::str::Chars<'a>>,
    delim: char,
    max_cell_chars: usize,
    max_columns: usize,
    overflowed: bool,
    /// Set once the input is exhausted, so a later `next` never restarts.
    done: bool,
    /// Characters pulled so far — the bounded-work measure the test reads; it
    /// does not exist in the production build.
    #[cfg(test)]
    scanned: usize,
}

impl DelimitedRecords<'_> {
    fn new(text: &str, delim: char, max_cell_chars: usize, max_columns: usize) -> DelimitedRecords<'_> {
        DelimitedRecords {
            chars: text.chars().peekable(),
            delim,
            max_cell_chars,
            max_columns,
            overflowed: false,
            done: false,
            #[cfg(test)]
            scanned: 0,
        }
    }

    fn overflowed(&self) -> bool {
        self.overflowed
    }

    /// How many characters the parse has pulled so far (tests only).
    #[cfg(test)]
    fn scanned(&self) -> usize {
        self.scanned
    }

    /// Count one character pulled from the input (tests only). The per-instance
    /// count is what a parser-level test reads; the thread-local total is what
    /// the CARD build's test reads, so it can see that `delimited_table` stopped
    /// pulling even though it holds no handle on the parser.
    #[inline]
    fn count(&mut self) {
        #[cfg(test)]
        {
            self.scanned += 1;
            DELIMITED_SCANNED.with(|total| total.set(total.get() + 1));
        }
    }
}

impl Iterator for DelimitedRecords<'_> {
    type Item = Vec<String>;

    fn next(&mut self) -> Option<Vec<String>> {
        if self.done {
            return None;
        }
        let mut record: Vec<String> = Vec::new();
        let mut cell = BoundedCell::default();
        let mut quoted = false;
        // Whether the current record has seen anything (a delimiter or a
        // non-blank character): a blank line carries none and is dropped.
        let mut touched = false;
        while let Some(c) = self.chars.next() {
            self.count();
            if quoted {
                match c {
                    '"' if self.chars.peek() == Some(&'"') => {
                        self.overflowed |= cell.push('"', self.max_cell_chars);
                        self.chars.next();
                        self.count();
                    }
                    '"' => quoted = false,
                    _ => self.overflowed |= cell.push(c, self.max_cell_chars),
                }
                continue;
            }
            if c == '"' && cell.is_blank() {
                quoted = true;
                touched = true;
            } else if c == self.delim {
                self.overflowed |= push_record_cell(&mut record, &mut cell, self.max_columns);
                touched = true;
            } else if c == '\n' || c == '\r' {
                if c == '\r' && self.chars.peek() == Some(&'\n') {
                    self.chars.next();
                    self.count();
                }
                self.overflowed |= push_record_cell(&mut record, &mut cell, self.max_columns);
                if touched {
                    return Some(std::mem::take(&mut record));
                }
                record.clear();
                touched = false;
            } else {
                if !c.is_whitespace() {
                    touched = true;
                }
                self.overflowed |= cell.push(c, self.max_cell_chars);
            }
        }
        // The final record: a file may not end in a newline.
        self.done = true;
        if touched {
            self.overflowed |= push_record_cell(&mut record, &mut cell, self.max_columns);
            Some(record)
        } else {
            None
        }
    }
}

/// One parsed cell, bounded: it stores at most its parser's limit + 1
/// characters (the one extra lets [`clip_cell`] see the cell was cut), skips
/// its leading whitespace (trimmed either way), and counts every character it
/// consumes — so a pathological field can never grow without limit.
#[derive(Default)]
struct BoundedCell {
    text: String,
    /// Characters consumed since the first non-whitespace one; leading
    /// whitespace is trimmed anyway and so is not counted.
    counted: usize,
    /// Whether a non-whitespace character has been consumed: a cell with none
    /// is blank, which is what lets a `"` open a quoted field.
    started: bool,
}

impl BoundedCell {
    /// Append `c`, holding the stored text to `max_chars` + 1 characters.
    /// Returns true once the input exceeds the storage bound.
    fn push(&mut self, c: char, max_chars: usize) -> bool {
        if !self.started {
            if c.is_whitespace() {
                return false;
            }
            self.started = true;
        }
        if self.counted <= max_chars {
            self.text.push(c);
        }
        self.counted += 1;
        self.counted > max_chars
    }

    /// Whether the cell has seen no non-whitespace character yet.
    fn is_blank(&self) -> bool {
        !self.started
    }

    /// The cell's text, trimmed like the whole-file parser did, and reset for
    /// the next cell.
    fn take(&mut self) -> String {
        let text = std::mem::take(&mut self.text);
        self.counted = 0;
        self.started = false;
        text.trim().to_string()
    }

    /// Discard the cell's text (a column past the cap) and reset.
    fn reset(&mut self) {
        self.text.clear();
        self.counted = 0;
        self.started = false;
    }
}

/// Push one parsed cell onto a record, holding the record to
/// [`MAX_PREVIEW_COLUMNS`] + 1 cells: one past the column cap, which is enough
/// for the renderer's `cut` to see the row was wide. Any further cell is
/// dropped with its text, so a million-column row cannot materialize.
fn push_record_cell(record: &mut Vec<String>, cell: &mut BoundedCell, max_columns: usize) -> bool {
    if record.len() <= max_columns {
        record.push(cell.take());
        false
    } else {
        cell.reset();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feishu::card::{budget, clip};

    /// The per-chunk size `ViewerKind::Text` fenced before #769 (the removed
    /// `PREVIEW_CHUNK_CHARS`): the old render split anything longer into several
    /// elements, so a card rendering such a fixture as ONE element is a shape
    /// the old code could not produce.
    const OLD_PREVIEW_CHUNK_CHARS: usize = budget::CARD_ELEMENT.max - 64;

    fn key() -> ThreadKey {
        ThreadKey::new("chat_1".into(), "chat_1".into())
    }

    /// The card's visible text (every `content`/`text` field, walked) —
    /// `card_text`'s rule, local so the card layer's own tests need no bridge
    /// harness.
    fn card_text(card: &serde_json::Value) -> String {
        fn walk(value: &serde_json::Value, out: &mut Vec<String>) {
            match value {
                serde_json::Value::Object(map) => {
                    for (key, v) in map {
                        match (key.as_str(), v.as_str()) {
                            ("content" | "text", Some(s)) => out.push(s.to_string()),
                            _ => walk(v, out),
                        }
                    }
                }
                serde_json::Value::Array(items) => items.iter().for_each(|v| walk(v, out)),
                _ => {}
            }
        }
        let mut out = Vec::new();
        walk(card, &mut out);
        out.join("\n")
    }

    /// Every button element on the card, in walk order.
    fn card_buttons(card: &serde_json::Value) -> Vec<&serde_json::Value> {
        fn walk<'a>(value: &'a serde_json::Value, out: &mut Vec<&'a serde_json::Value>) {
            match value {
                serde_json::Value::Object(map) => {
                    if map.get("tag").and_then(|t| t.as_str()) == Some("button") {
                        out.push(value);
                    }
                    map.values().for_each(|v| walk(v, out));
                }
                serde_json::Value::Array(items) => items.iter().for_each(|v| walk(v, out)),
                _ => {}
            }
        }
        let mut out = Vec::new();
        walk(card, &mut out);
        out
    }

    /// The card's fenced preview blocks, in body order: the markdown elements
    /// that open a fence (never the naming block, note or tracking line).
    fn preview_blocks(card: &serde_json::Value) -> Vec<&str> {
        card["body"]["elements"]
            .as_array()
            .expect("the card body carries elements")
            .iter()
            .filter_map(|element| {
                element["content"]
                    .as_str()
                    .filter(|content| content.starts_with("```"))
            })
            .collect()
    }

    fn body_elements(card: &serde_json::Value) -> &[serde_json::Value] {
        card["body"]["elements"]
            .as_array()
            .expect("the card body carries elements")
    }

    /// The body index of the named element, failing the test with the whole
    /// card when the lane no longer renders it.
    fn body_index(card: &serde_json::Value, what: &str, find: impl Fn(&serde_json::Value) -> bool) -> usize {
        body_elements(card)
            .iter()
            .position(find)
            .unwrap_or_else(|| panic!("{what} missing from card: {card}"))
    }

    /// The control row's body index: the `column_set` carrying 「🔄 重新读取」.
    fn controls_index(card: &serde_json::Value) -> usize {
        body_index(card, "viewer control row", |element| {
            element["tag"] == "column_set"
                && card_buttons(element)
                    .iter()
                    .any(|button| button["text"]["content"] == "🔄 重新读取")
        })
    }

    /// Whether the card carries the shared pager — any page-targeting button.
    fn has_pager(card: &serde_json::Value) -> bool {
        card_buttons(card)
            .iter()
            .any(|button| button["value"]["op"] == "page")
    }

    /// The two text shapes' boundary, read off what the CARD renders: the last
    /// text length that still renders as one whole block `(whole, paged)`, and
    /// the first that pages. The predicate is monotone in length, so a binary
    /// search reaches the adjacent pair in ~30 card builds rather than one per
    /// length — and it never re-derives the budget arithmetic the render uses.
    fn whole_and_paged_boundary() -> (usize, usize) {
        let text_card = |len: usize| {
            build_viewer_card(
                &key(),
                view("/tmp/notes.txt", ViewerKind::Text, Some("txt"), &"x".repeat(len)),
            )
        };
        let pages = |len: usize| has_pager(&text_card(len));
        let mut whole = 0usize;
        let mut paged = 1usize;
        while !pages(paged) {
            whole = paged;
            paged *= 2;
        }
        while whole + 1 < paged {
            let mid = whole + (paged - whole) / 2;
            if pages(mid) {
                paged = mid;
            } else {
                whole = mid;
            }
        }
        (whole, paged)
    }

    fn view<'a>(path: &'a str, kind: ViewerKind, ext: Option<&'a str>, text: &'a str) -> ViewerCard<'a> {
        ViewerCard {
            path,
            session_dir: None,
            size: text.len() as u64,
            kind,
            ext,
            text,
            content_identity: None,
            truncated: false,
            page: 1,
            view: None,
            return_to: None,
            lane: None,
            overflowed: false,
            notice: None,
        }
    }

    /// A whole-bytes lane on `view`, for the image/binary card shapes.
    fn with_lane<'a>(
        mut view: ViewerCard<'a>,
        mime: &str,
        name: &str,
        size: u64,
        delivery: FileDelivery,
    ) -> ViewerCard<'a> {
        view.lane = Some(ViewerFileLane {
            mime: mime.to_string(),
            name: name.to_string(),
            size,
            delivery,
            content_identity: None,
            embedded_image_key: None,
            rich_message_id: None,
            refresh_failed: false,
        });
        view
    }

    /// The map's own verification moved to [`super::lang`] with the table: it
    /// pins the measured tokens (`cs`, `typescript`, the short aliases) and the
    /// spellings that render plain. Here only the viewer's contract: an
    /// extension with no honest token still renders as plain text rather than a
    /// near-miss highlight (ADR-0083 §6).
    #[test]
    fn an_extension_without_a_token_stays_plain_text() {
        assert_eq!(language_token(Some("log")), PLAIN_TEXT);
        assert_eq!(language_token(Some("env")), PLAIN_TEXT);
        assert_eq!(language_token(Some("zzz")), PLAIN_TEXT);
        assert_eq!(language_token(None), PLAIN_TEXT);
    }

    /// The two text shapes: a `.csv`/`.tsv` file is a table, everything else is
    /// code — and the language token follows the extension.
    #[test]
    fn kind_and_language_follow_the_extension() {
        assert_eq!(kind_for_extension(Some("csv")), ViewerKind::Delimited);
        assert_eq!(kind_for_extension(Some("TSV")), ViewerKind::Delimited);
        assert_eq!(kind_for_extension(Some("rs")), ViewerKind::Text);
        assert_eq!(kind_for_extension(None), ViewerKind::Text);
    }

    /// The delimited preview is a markdown table: quoted delimiters stay one
    /// cell, a `|` in a cell cannot split the row, and rows past the platform's
    /// cap are dropped and reported.
    #[test]
    fn delimited_preview_is_a_markdown_table() {
        let (table, cut) =
            delimited_table("name,age\n\"Doe, Jane\",41\nbob\",42\n", ',', PREVIEW_JSON_BUDGET).unwrap();
        assert_eq!(
            table,
            "| name | age |\n| --- | --- |\n| Doe, Jane | 41 |\n| bob\" | 42 |"
        );
        assert_eq!(
            cut,
            TableCut {
                rows_shown: 2,
                ..TableCut::default()
            },
            "nothing was cut"
        );

        let (piped, _) = delimited_table("a|b,c\nd,e", ',', PREVIEW_JSON_BUDGET).unwrap();
        assert!(
            piped.contains("| a\\|b | c |"),
            "a pipe in a cell is escaped: {piped}"
        );

        let wide = format!(
            "{}\n{}",
            (1..=30).map(|i| i.to_string()).collect::<Vec<_>>().join(","),
            "x"
        );
        let (table, cut) = delimited_table(&wide, ',', PREVIEW_JSON_BUDGET).unwrap();
        assert_eq!(
            table.lines().next().unwrap().matches('|').count(),
            MAX_PREVIEW_COLUMNS + 1
        );
        assert!(
            cut.columns_dropped,
            "columns past the cap are dropped and reported"
        );

        let long = (0..MAX_TABLE_ROWS + 5)
            .map(|i| format!("r{i},1"))
            .collect::<Vec<_>>()
            .join("\n");
        let (table, cut) = delimited_table(&long, ',', PREVIEW_JSON_BUDGET).unwrap();
        assert_eq!(
            table.lines().count(),
            MAX_TABLE_ROWS + 2,
            "header + delimiter + capped body"
        );
        assert!(cut.rows_dropped, "a table past the row cap says so");

        assert!(
            delimited_table("   \n\n", ',', PREVIEW_JSON_BUDGET).is_none(),
            "no rows, no table"
        );
    }

    /// A quoted field may carry the delimiter, an escaped `""` for a literal
    /// quote, and an EMBEDDED NEWLINE: such a field is ONE cell of ONE record,
    /// never two rows (ADR-0083 §6, finding #739 §2). The newline is flattened
    /// in the rendered row, so the markdown table stays structurally valid.
    #[test]
    fn delimited_preview_keeps_a_quoted_newline_in_one_cell() {
        let text = "name,note\nann,\"first\nsecond\"\nbob,\"say \"\"hi\"\"\"\n";
        let (table, cut) = delimited_table(text, ',', PREVIEW_JSON_BUDGET).unwrap();
        assert_eq!(
            table,
            "| name | note |\n| --- | --- |\n| ann | first second |\n| bob | say \"hi\" |"
        );
        assert_eq!(
            cut,
            TableCut {
                rows_shown: 2,
                ..TableCut::default()
            }
        );

        // The parser is the pin: two records, the first body row carrying the
        // newline inside its second cell until `table_row` flattens it.
        assert_eq!(
            delimited_records(text, ',').collect::<Vec<_>>(),
            vec![
                vec!["name".to_string(), "note".to_string()],
                vec!["ann".to_string(), "first\nsecond".to_string()],
                vec!["bob".to_string(), "say \"hi\"".to_string()],
            ]
        );

        // A CRLF inside quotes is data too, and a CRLF line ending still ends a
        // record.
        assert_eq!(
            delimited_records("a,b\r\nc,\"d\r\ne\"\r\n", ',').collect::<Vec<_>>(),
            vec![
                vec!["a".to_string(), "b".to_string()],
                vec!["c".to_string(), "d\r\ne".to_string()],
            ]
        );
    }

    /// An oversized delimited file — one ~30 KB field, then a table of very wide
    /// rows — is clipped and budgeted: the card stays under its own JSON limit
    /// and the cut is reported, never an invalid card (finding #739 §1).
    #[test]
    fn an_oversized_delimited_preview_stays_within_the_card_budget() {
        // One row with a single ~30 KB field: the cell is clipped, honestly.
        let huge_cell = format!("name,notes\nrow,{}", "x".repeat(30_000));
        let (table, cut) = delimited_table(&huge_cell, ',', PREVIEW_JSON_BUDGET).unwrap();
        assert!(cut.cells, "a long cell is clipped: {cut:?}");
        assert!(
            table.len() < 1_000,
            "the ~30 KB field must not reach the table: {}",
            table.len()
        );
        assert!(table.contains('…'), "the clip is visible: {table}");

        let card = build_viewer_card(
            &key(),
            view("/tmp/huge.csv", ViewerKind::Delimited, Some("csv"), &huge_cell),
        );
        let json_len = serde_json::to_string(&card).unwrap().len();
        assert!(
            json_len < MAX_CARD_JSON_CHARS,
            "the card must fit its own budget: {json_len}"
        );
        let text = card_text(&card);
        assert!(text.contains("单元格已截断"), "the cut is stated: {text}");

        // Many rows, every cell near the clip: the row budget stops the table
        // before the card's JSON budget can be outgrown.
        let wide = format!(
            "{}\n{}",
            "name,notes",
            (0..MAX_TABLE_ROWS + 10)
                .map(|i| format!("r{i},{}", "y".repeat(5_000)))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let card = build_viewer_card(
            &key(),
            view("/tmp/wide.csv", ViewerKind::Delimited, Some("csv"), &wide),
        );
        let json_len = serde_json::to_string(&card).unwrap().len();
        assert!(
            json_len < MAX_CARD_JSON_CHARS,
            "a CSV of wide rows must stay within the card budget: {json_len}"
        );
        let text = card_text(&card);
        assert!(text.contains("后续行未显示"), "the row cut is stated: {text}");
        assert!(text.contains("单元格已截断"), "the cell clip is stated: {text}");
    }

    #[test]
    fn delimited_budget_note_reports_the_rows_shown_and_budget_cut() {
        let header = (0..MAX_PREVIEW_COLUMNS)
            .map(|i| format!("column{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let row = (0..MAX_PREVIEW_COLUMNS)
            .map(|_| "x".repeat(MAX_CELL_CHARS - 10))
            .collect::<Vec<_>>()
            .join(",");
        let csv = format!(
            "{header}\n{}",
            std::iter::repeat_n(row, 100).collect::<Vec<_>>().join("\n")
        );
        let card = build_viewer_card(
            &key(),
            view("/work/large.csv", ViewerKind::Delimited, Some("csv"), &csv),
        );
        let text = card_text(&card);
        let note = text
            .lines()
            .find(|line| line.contains("预算不足"))
            .unwrap_or_else(|| panic!("the budget cut is stated: {text}"));

        assert!(note.contains("显示 "), "the note gives rows shown: {note}");
        assert!(
            note.contains("后续行未显示"),
            "the note names omitted rows: {note}"
        );
        assert!(!note.contains("仅显示前 49 行"), "no false fixed count: {note}");
    }

    #[test]
    fn delimited_columns_only_note_does_not_claim_rows_were_cut() {
        let header = (0..=MAX_PREVIEW_COLUMNS)
            .map(|i| format!("column{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let row = (0..=MAX_PREVIEW_COLUMNS)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let csv = format!("{header}\n{row}");
        let card = build_viewer_card(
            &key(),
            view("/work/wide.csv", ViewerKind::Delimited, Some("csv"), &csv),
        );
        let text = card_text(&card);
        let note = text
            .lines()
            .find(|line| line.contains("列已省略"))
            .unwrap_or_else(|| panic!("the dropped column is stated: {text}"));

        assert!(note.contains("显示 1 行"), "the row count is honest: {note}");
        assert!(
            note.contains(&format!("超出前 {MAX_PREVIEW_COLUMNS} 列")),
            "the column cap is stated: {note}"
        );
        assert!(!note.contains("后续行未显示"), "rows were not dropped: {note}");
        assert!(!note.contains("预算不足"), "the budget was not exhausted: {note}");
    }

    /// A delimited file far larger than any card — hundreds of thousands of
    /// tiny rows — is parsed only as far as the card's caps require: the parser
    /// pulls a bounded prefix of the file (never the whole of it), the card
    /// stays valid, and one pathological field is bounded too. This is the fix
    /// for finding #739 §1 (round 2): an eager parse materializes the whole
    /// file before the row cap can ever apply.
    #[test]
    fn a_huge_delimited_file_is_parsed_only_as_far_as_the_card_needs() {
        // ~1.6 MB over 400k tiny rows: cheap to build, and far past what any
        // card renders. The test itself must not expand into record form.
        let rows = 400_000;
        let mut csv = String::with_capacity(rows * 4 + 8);
        csv.push_str("n,v\n");
        for _ in 0..rows {
            csv.push_str("a,1\n");
        }

        // Bounded WORK: pulling only the records the card needs must scan a
        // small prefix of the file, not all of it.
        let mut records = delimited_records(&csv, ',');
        assert_eq!(records.next().unwrap(), vec!["n", "v"]);
        let body = records.by_ref().take(MAX_TABLE_ROWS + 1).count();
        assert_eq!(body, MAX_TABLE_ROWS + 1);
        assert!(
            records.scanned() < csv.len() / 4,
            "the parse must not scan the whole file: {} of {} chars",
            records.scanned(),
            csv.len()
        );

        // Bounded OUTPUT: the card renders the capped table, stays valid, and
        // says the table was cut.
        let card = build_viewer_card(
            &key(),
            view("/tmp/many.csv", ViewerKind::Delimited, Some("csv"), &csv),
        );
        let json_len = serde_json::to_string(&card).unwrap().len();
        assert!(
            json_len < MAX_CARD_JSON_CHARS,
            "the card must fit its own budget: {json_len}"
        );
        let text = card_text(&card);
        assert!(text.contains("后续行未显示"), "the row cut is stated: {text}");

        // One pathological field (a whole 8 MB cell) is bounded before it can
        // materialize: the parser stores a clipped prefix, no more.
        let mut giant = String::from("h\n");
        giant.push_str(&"x".repeat(crate::bridge::viewer::PREVIEW_READ_CAP));
        let cell = delimited_records(&giant, ',').nth(1).unwrap().pop().unwrap();
        assert!(
            cell.chars().count() <= MAX_CELL_CHARS + 1,
            "a giant field is bounded to the cell cap: {}",
            cell.chars().count()
        );
    }

    /// The parser-level test above proves the laziness of `delimited_records`;
    /// this one proves the CARD BUILD actually relies on it. It asserts the
    /// bounded scan from `build_viewer_card` (via the thread-local the parser
    /// feeds), so a regression that collected every record before rendering —
    /// `delimited_table` calling `records.collect()` — fails here, even though
    /// the card's rendered output (a capped table) would look identical
    /// (finding #739 §1, round 2).
    #[test]
    fn the_card_build_parses_a_delimited_preview_lazily() {
        let rows = 400_000;
        let mut csv = String::with_capacity(rows * 4 + 8);
        csv.push_str("n,v\n");
        for _ in 0..rows {
            csv.push_str("a,1\n");
        }

        DELIMITED_SCANNED.with(|total| total.set(0));
        let card = build_viewer_card(
            &key(),
            view("/tmp/many.csv", ViewerKind::Delimited, Some("csv"), &csv),
        );
        let scanned = DELIMITED_SCANNED.with(|total| total.get());
        assert!(
            scanned > 0,
            "the card build did parse the preview (0 chars scanned)"
        );
        assert!(
            scanned < csv.len() / 4,
            "the card build must not scan the whole file: {scanned} of {} chars",
            csv.len()
        );
        // The rendered table is unchanged by the laziness: it still says it was
        // cut.
        let text = card_text(&card);
        assert!(text.contains("后续行未显示"), "the row cut is stated: {text}");
    }

    /// The card names the file it shows: the resolved path, its size and its
    /// type — and its body is a fenced block carrying the extension's token.
    #[test]
    fn viewer_card_names_the_file_and_fences_the_preview() {
        let card = build_viewer_card(
            &key(),
            view(
                "/tmp/proj/src/main.rs",
                ViewerKind::Text,
                Some("rs"),
                "fn main() {}\n",
            ),
        );
        let text = card_text(&card);
        assert!(
            text.contains("/tmp/proj/src/main.rs"),
            "the resolved path: {text}"
        );
        assert!(text.contains("13 B"), "the size: {text}");
        assert!(text.contains("文本（.rs）"), "the type: {text}");
        assert!(text.contains("```rust"), "the language token: {text}");
        assert!(text.contains("fn main() {}"), "the body: {text}");
        assert!(
            !text.contains("已截断"),
            "a short preview is not truncated: {text}"
        );
        // The viewer's own entry into the directory browser.
        let buttons = card_buttons(&card);
        let out = buttons
            .iter()
            .find(|b| b["text"]["content"] == "📂 所在目录")
            .unwrap_or_else(|| panic!("所在目录 button missing on {text}"));
        let expected_parent = std::path::Path::new("/tmp/proj/src/main.rs")
            .parent()
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert_eq!(out["value"]["action"], "dir");
        assert_eq!(out["value"]["view"], "browse");
        assert_eq!(out["value"]["op"], "go");
        assert_eq!(out["value"]["dir"], expected_parent);
        assert_eq!(out["value"]["chat_id"], "chat_1");
        assert_eq!(out["value"]["thread_id"], "chat_1");
    }

    /// #1261: Feishu folds a tall card on PC, so every lane's control row sits
    /// before its preview rather than after it. The binary lane has no preview;
    /// its tracking line stays below the controls. Each lane's fixture names a
    /// distinct preview shape so the index check cannot pass on the wrong
    /// markdown element.
    #[test]
    fn viewer_controls_precede_the_preview_in_every_lane() {
        let assert_before_preview =
            |card: &serde_json::Value, what: &str, find: &dyn Fn(&serde_json::Value) -> bool| {
                let controls = controls_index(card);
                let preview = body_index(card, what, find);
                assert!(
                    controls < preview,
                    "{what}: controls at {controls}, preview at {preview}: {card}"
                );
            };

        let text_source = build_viewer_card(
            &key(),
            view(
                "/tmp/proj/main.rs",
                ViewerKind::Text,
                Some("rs"),
                "fn main() {}\n",
            ),
        );
        assert_eq!(preview_blocks(&text_source).len(), 1);
        let source_block = preview_blocks(&text_source)[0];
        assert_before_preview(&text_source, "text source preview", &|e| {
            e["content"] == source_block
        });

        let mut rendered_view = view(
            "/tmp/proj/notes.md",
            ViewerKind::Text,
            Some("md"),
            "# heading\n\nbody line\n",
        );
        rendered_view.view = Some(ViewerView::Rendered);
        let text_rendered = build_viewer_card(&key(), rendered_view);
        assert_before_preview(&text_rendered, "rendered preview", &|e| {
            e["content"]
                .as_str()
                .is_some_and(|content| content.contains("body line"))
        });

        let table = build_viewer_card(
            &key(),
            view(
                "/tmp/proj/people.csv",
                ViewerKind::Delimited,
                Some("csv"),
                "name,age\nann,3\n",
            ),
        );
        assert_before_preview(&table, "table preview", &|e| {
            e["content"]
                .as_str()
                .is_some_and(|content| content.starts_with("| name | age |"))
        });

        let image = build_viewer_card(
            &key(),
            with_lane(
                view("/tmp/proj/shot.png", ViewerKind::Image, Some("png"), ""),
                "image/png",
                "shot.png",
                2048,
                FileDelivery::Embedded {
                    image_key: "img_v2_shot".into(),
                },
            ),
        );
        assert_before_preview(&image, "image preview", &|e| e["tag"] == "img");

        let binary = build_viewer_card(
            &key(),
            with_lane(
                view("/tmp/proj/archive.zip", ViewerKind::Binary, Some("zip"), ""),
                "application/zip",
                "archive.zip",
                3_145_728,
                FileDelivery::SentAsFile,
            ),
        );
        assert!(preview_blocks(&binary).is_empty(), "binary has no preview block");
        let controls = controls_index(&binary);
        let tail = body_index(&binary, "binary tracking line", |e| {
            e["content"]
                .as_str()
                .is_some_and(|content| content.contains("📎 archive.zip"))
        });
        assert!(
            controls < tail,
            "binary: controls at {controls}, tail at {tail}: {binary}"
        );
    }

    /// #1261: the pager moves with the control row, ahead of the paged preview,
    /// as its own element so the serialized card keeps the same bytes.
    #[test]
    fn viewer_pager_leads_the_paged_preview() {
        let body: String = (0..8_000)
            .map(|i| format!("line {i}: {}\n", "y".repeat(64)))
            .collect();
        let card = build_viewer_card(&key(), view("/tmp/big.txt", ViewerKind::Text, Some("txt"), &body));
        assert!(has_pager(&card), "the fixture pages");
        let controls = controls_index(&card);
        let pager = body_index(&card, "pager", |e| {
            e["tag"] == "column_set"
                && card_buttons(e)
                    .iter()
                    .any(|button| button["value"]["op"] == "page")
        });
        let block = preview_blocks(&card)[0];
        let preview = body_index(&card, "paged preview", |e| e["content"] == block);
        assert!(
            controls < pager && pager < preview,
            "controls {controls}, pager {pager}, preview {preview}: {card}"
        );
    }

    /// #1261: the naming block stays first and every note describing the
    /// preview — truncation, table cut, change notice, lane line — stays after
    /// it.
    #[test]
    fn viewer_tail_notes_stay_below_the_preview() {
        let mut viewer = with_lane(
            view(
                "/tmp/proj/notes.txt",
                ViewerKind::Text,
                Some("txt"),
                "line one\nline two\n",
            ),
            "text/plain",
            "notes.txt",
            18,
            FileDelivery::SentAsFile,
        );
        viewer.truncated = true;
        viewer.notice = Some(PAGE_CONTENT_CHANGED_NOTE);
        let card = build_viewer_card(&key(), viewer);
        assert_eq!(body_elements(&card)[0]["tag"], "markdown");
        assert!(
            body_elements(&card)[0]["content"]
                .as_str()
                .is_some_and(|content| content.contains("**文件**")),
            "the naming block is the first element: {card}"
        );
        let controls = controls_index(&card);
        let block = preview_blocks(&card)[0];
        let preview = body_index(&card, "text preview", |e| e["content"] == block);
        let truncated = body_index(&card, "truncation note", |e| {
            e["content"]
                .as_str()
                .is_some_and(|content| content.contains("预览已截断"))
        });
        let notice = body_index(&card, "change notice", |e| {
            e["content"]
                .as_str()
                .is_some_and(|content| content.contains("文件在打开后已变化"))
        });
        let lane = body_index(&card, "lane line", |e| {
            e["content"]
                .as_str()
                .is_some_and(|content| content.contains("📎 notes.txt"))
        });
        assert!(controls < preview, "controls lead the preview: {card}");
        assert!(
            preview < truncated && truncated < notice && notice < lane,
            "tail notes stay below the preview in order: {card}"
        );

        let csv = format!(
            "h1,h2\n{}",
            (0..=MAX_TABLE_ROWS)
                .map(|i| format!("r{i},v{i}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let table = build_viewer_card(
            &key(),
            view("/tmp/proj/many.csv", ViewerKind::Delimited, Some("csv"), &csv),
        );
        let controls = controls_index(&table);
        let preview = body_index(&table, "table preview", |e| {
            e["content"]
                .as_str()
                .is_some_and(|content| content.starts_with("| h1 | h2 |"))
        });
        let cut = body_index(&table, "table cut note", |e| {
            e["content"]
                .as_str()
                .is_some_and(|content| content.contains("后续行未显示"))
        });
        assert!(
            controls < preview && preview < cut,
            "the table cut note stays below the table: {table}"
        );
    }

    /// #1261: the failure card already put its explanation before its button
    /// row; that order is the same shape the viewer now uses.
    #[test]
    fn viewer_failure_card_keeps_its_message_before_controls() {
        let card = build_viewer_failure_card(
            &key(),
            "/tmp/proj/a.txt",
            "文件已不可读",
            Some(BrowseView {
                dir: "/tmp/proj",
                show_hidden: false,
                keyword: "",
                page: 1,
            }),
        );
        let elements = body_elements(&card);
        assert_eq!(elements.len(), 2);
        assert_eq!(elements[0]["tag"], "markdown");
        assert!(
            elements[0]["content"]
                .as_str()
                .is_some_and(|content| content.contains("文件已不可读"))
        );
        assert_eq!(elements[1]["tag"], "column_set");
        assert!(
            card_buttons(&card)
                .iter()
                .any(|button| button["text"]["content"] == "← 返回目录")
        );
    }

    /// ADR-0083 §4 (amended #771): the scope is a privacy hint carried by the
    /// ADR and the user guide, not a line repeated on every viewer card. An
    /// outside-session path renders its resolved path like any other — the
    /// naming block is 文件 / 大小 / 类型 and nothing more.
    #[test]
    fn viewer_names_an_outside_session_path_without_a_scope_notice() {
        let mut viewer = view(
            "/tmp/outside/notes.md",
            ViewerKind::Text,
            Some("md"),
            "private notes",
        );
        viewer.session_dir = Some("/tmp/session");
        let card = build_viewer_card(&key(), viewer);

        let text = card_text(&card);
        assert!(
            text.contains("/tmp/outside/notes.md"),
            "the resolved path is still named: {text}"
        );
        assert!(text.contains("**大小**"), "the size is named: {text}");
        assert!(text.contains("文本（.md）"), "the type is named: {text}");
        assert!(
            !text.contains("⚠️"),
            "no warning row on an outside-session path: {text}"
        );
        assert!(
            !text.contains("会话目录之外"),
            "the card no longer repeats the scope: {text}"
        );
        assert!(
            !text.contains("不是访问边界"),
            "the card no longer implies a boundary: {text}"
        );
    }

    /// ADR-0052/0083: re-read is stateless and carries the resolved path, the
    /// current viewer page and the complete browse listing to return to.
    #[test]
    fn reread_payload_round_trips_viewer_and_return_listing_state() {
        let mut view = view(
            "/tmp/proj/src/main.rs",
            ViewerKind::Text,
            Some("rs"),
            "fn main() {}\n",
        );
        view.page = 2;
        view.return_to = Some(super::super::session::BrowseView {
            dir: "/tmp/proj",
            show_hidden: true,
            keyword: "main",
            page: 3,
        });
        let card = build_viewer_card(&key(), view);
        let reread = card_buttons(&card)
            .into_iter()
            .find(|button| button["text"]["content"] == "🔄 重新读取")
            .expect("every File Viewer offers a re-read")
            .clone();
        assert_eq!(reread["value"]["action"], "file");
        assert_eq!(reread["value"]["op"], "reread");
        assert_eq!(reread["value"]["path"], "/tmp/proj/src/main.rs");
        assert_eq!(reread["value"]["page"], 2);
        assert_eq!(reread["value"]["return_dir"], "/tmp/proj");
        assert!(reread["value"]["return_show_hidden"].as_bool().unwrap());
        assert_eq!(reread["value"]["return_keyword"], "main");
        assert_eq!(reread["value"]["return_page"], 3);
    }

    /// An extension the platform has no token for degrades honestly, and a
    /// `.csv` previews as a table rather than a code block.
    #[test]
    fn unmapped_extensions_say_plain_text_and_csv_is_a_table() {
        let card = build_viewer_card(
            &key(),
            view("/tmp/run.log", ViewerKind::Text, Some("log"), "boom\n"),
        );
        let text = card_text(&card);
        assert!(text.contains("```plain_text"), "{text}");
        assert!(text.contains("文本（.log）"), "{text}");

        let card = build_viewer_card(
            &key(),
            view(
                "/tmp/people.csv",
                ViewerKind::Delimited,
                Some("csv"),
                "name,age\nann,3\n",
            ),
        );
        let text = card_text(&card);
        assert!(text.contains("表格（.csv）"), "{text}");
        assert!(text.contains("| name | age |"), "{text}");
        assert!(text.contains("| ann | 3 |"), "{text}");
        assert!(!text.contains("```"), "a table is not fenced: {text}");
    }

    /// 「← 返回目录」 rides only a viewer opened from a browse listing, and its
    /// payload carries that listing's whole state (ADR-0083 §3) — the shape the
    /// browse handler's `restore` op reads (#742 passes the listing in).
    #[test]
    fn return_button_carries_the_browse_listing_state() {
        let mut with_return = view("/tmp/proj/a.txt", ViewerKind::Text, Some("txt"), "hi");
        with_return.return_to = Some(BrowseView {
            dir: "/tmp/proj",
            show_hidden: true,
            keyword: "a",
            page: 3,
        });
        let card = build_viewer_card(&key(), with_return);
        let buttons = card_buttons(&card);
        let back = buttons
            .iter()
            .find(|b| b["text"]["content"] == "← 返回目录")
            .expect("返回目录 button");
        assert_eq!(back["value"]["action"], "dir");
        assert_eq!(back["value"]["view"], "browse");
        assert_eq!(back["value"]["op"], "restore");
        assert_eq!(back["value"]["dir"], "/tmp/proj");
        assert_eq!(back["value"]["show_hidden"], true);
        assert_eq!(back["value"]["keyword"], "a");
        assert_eq!(back["value"]["page"], 3);
        assert!(
            !buttons.iter().any(|b| b["text"]["content"] == "📂 所在目录"),
            "a browse-opened viewer offers the return target instead of its parent"
        );

        // A `/cat` viewer has no listing to return to.
        let card = build_viewer_card(
            &key(),
            view("/tmp/proj/a.txt", ViewerKind::Text, Some("txt"), "hi"),
        );
        assert!(
            !card_buttons(&card)
                .iter()
                .any(|b| b["text"]["content"] == "← 返回目录"),
            "no return button without a listing"
        );
        assert!(
            card_buttons(&card)
                .iter()
                .any(|b| b["text"]["content"] == "📂 所在目录"),
            "a /cat viewer offers its parent directory"
        );
    }

    /// An image the open lane embedded: the card names it 图片, renders the
    /// `img` element carrying the reusable `image_key`, and its tracking line
    /// says 已内嵌 (ADR-0083 §5).
    #[test]
    fn image_kind_embeds_the_image_and_shows_the_embedded_line() {
        let card = build_viewer_card(
            &key(),
            with_lane(
                view("/tmp/proj/shot.png", ViewerKind::Image, Some("png"), ""),
                "image/png",
                "shot.png",
                2048,
                FileDelivery::Embedded {
                    image_key: "img_v2_shot".into(),
                },
            ),
        );
        let text = card_text(&card);
        assert!(text.contains("图片（.png）"), "the type is named: {text}");
        assert!(
            text.contains("📎 shot.png · image/png · 2.0 KB · 已内嵌"),
            "the tracking line: {text}"
        );

        fn find_img<'a>(value: &'a serde_json::Value, out: &mut Vec<&'a serde_json::Value>) {
            match value {
                serde_json::Value::Object(map) => {
                    if map.get("tag").and_then(|t| t.as_str()) == Some("img") {
                        out.push(value);
                    }
                    map.values().for_each(|v| find_img(v, out));
                }
                serde_json::Value::Array(items) => items.iter().for_each(|v| find_img(v, out)),
                _ => {}
            }
        }
        let mut images = Vec::new();
        find_img(&card, &mut images);
        assert_eq!(images.len(), 1, "exactly one embedded image: {card}");
        assert_eq!(images[0]["img_key"], "img_v2_shot");
        assert_eq!(images[0]["preview"], true, "a click enlarges it");
    }

    /// A pager rebuild whose file changed renders the change notice where the
    /// tracking line would be (#750): the stale lane was dropped, so no line
    /// claims a send — least of all `未发送`.
    #[test]
    fn a_changed_page_renders_the_notice_not_a_lane_line() {
        let mut view = view("/tmp/notes.txt", ViewerKind::Text, Some("txt"), "line\n");
        view.notice = Some(PAGE_CONTENT_CHANGED_NOTE);
        let text = card_text(&build_viewer_card(&key(), view));
        assert!(text.contains("文件在打开后已变化"), "{text}");
        assert!(!text.contains("📎"), "no lane line: {text}");
        assert!(!text.contains("未发送"), "no delivery outcome: {text}");
    }

    #[test]
    fn page_payload_recovers_a_completed_non_undelivered_lane() {
        let lane = lane_from_page_payload(&json!({
            "viewer_lane_mime": "image/png",
            "viewer_lane_name": "shot.png",
            "viewer_lane_size": "2048",
            "viewer_lane_delivery": "sent_as_file",
            "viewer_lane_image_key": "img_v2_shot",
            "viewer_lane_refresh_failed": "false",
        }))
        .expect("a completed whole-bytes lane survives a page flip");

        assert_eq!(lane.mime, "image/png");
        assert_eq!(lane.size, 2048);
        assert_eq!(lane.delivery, FileDelivery::SentAsFile);
        assert_eq!(lane.embedded_image_key.as_deref(), Some("img_v2_shot"));
    }

    /// A binary is delivered as a File Message: no preview element, a tracking
    /// line that says where the bytes went — and NO copy promising a client-side
    /// preview (the platform's 在线预览 list is unverified, ADR-0083 §10).
    #[test]
    fn binary_kind_shows_only_the_tracking_line() {
        let card = build_viewer_card(
            &key(),
            with_lane(
                view("/tmp/proj/archive.zip", ViewerKind::Binary, Some("zip"), ""),
                "application/zip",
                "archive.zip",
                3_145_728,
                FileDelivery::SentAsFile,
            ),
        );
        let text = card_text(&card);
        assert!(text.contains("二进制（.zip）"), "the type is named: {text}");
        assert!(
            text.contains("📎 archive.zip · application/zip · 3.0 MB · 已发送为文件消息"),
            "the tracking line: {text}"
        );
        assert!(!text.contains("```"), "a binary is not previewed: {text}");
        assert!(
            !text.contains("内联预览") && !text.contains("在线预览"),
            "no copy promises a client-side preview: {text}"
        );

        // A file past the 30MB cap (or a failed upload/send) says 未发送.
        let over = build_viewer_card(
            &key(),
            with_lane(
                view("/tmp/proj/huge.bin", ViewerKind::Binary, Some("bin"), ""),
                "application/octet-stream",
                "huge.bin",
                crate::feishu::file::MAX_FILE_BYTES + 1,
                FileDelivery::Undelivered,
            ),
        );
        assert!(card_text(&over).contains("未发送"), "{}", card_text(&over));
    }

    /// A viewer whose preview fits carries 「发为文件」 (ADR-0083 §5) — including
    /// a text preview, whose full bytes are the reason the button exists. Its
    /// payload names the RESOLVED path, routes to the Chat/Topic, and carries
    /// the browse listing's whole state so the PATCHed card can still return.
    #[test]
    fn fitting_viewers_carry_the_send_as_file_button() {
        let card = build_viewer_card(
            &key(),
            view("/tmp/proj/notes.md", ViewerKind::Text, Some("md"), "# hi\n"),
        );
        let buttons = card_buttons(&card);
        let send = buttons
            .iter()
            .find(|b| b["text"]["content"] == "发为文件")
            .unwrap_or_else(|| panic!("发为文件 button missing on {}", card_text(&card)));
        assert_eq!(send["value"]["action"], "file");
        assert_eq!(send["value"]["op"], "send");
        assert_eq!(send["value"]["path"], "/tmp/proj/notes.md");
        assert_eq!(send["value"]["chat_id"], "chat_1");
        assert_eq!(send["value"]["thread_id"], "chat_1");
        assert!(
            send["value"].get("return_dir").is_none(),
            "a /cat viewer has no listing to carry"
        );

        let mut from_browse = view("/tmp/proj/notes.md", ViewerKind::Text, Some("md"), "# hi\n");
        from_browse.return_to = Some(BrowseView {
            dir: "/tmp/proj",
            show_hidden: true,
            keyword: "no",
            page: 2,
        });
        let card = build_viewer_card(&key(), from_browse);
        let send = card_buttons(&card)
            .into_iter()
            .find(|b| b["text"]["content"] == "发为文件")
            .expect("发为文件 button");
        assert_eq!(send["value"]["return_dir"], "/tmp/proj");
        assert_eq!(send["value"]["return_show_hidden"], true);
        assert_eq!(send["value"]["return_keyword"], "no");
        assert_eq!(send["value"]["return_page"], 2);
    }

    /// #774: an HTML page leads with 「🌐 预览网页」 — its File Message is the
    /// only surface that renders the page — and keeps its source block. The
    /// transfer is the SAME action (file/send), so no new callback rides along.
    #[test]
    fn an_html_page_leads_with_the_page_preview_and_keeps_its_source() {
        let card = build_viewer_card(
            &key(),
            view(
                "/tmp/proj/index.html",
                ViewerKind::Text,
                Some("html"),
                "<h1>hi</h1>\n",
            ),
        );
        let text = card_text(&card);
        assert!(text.contains("```html"), "the source preview stays: {text}");

        let buttons = card_buttons(&card);
        assert_eq!(buttons[0]["text"]["content"], "🌐 预览网页");
        assert_eq!(buttons[0]["value"]["action"], "file");
        assert_eq!(buttons[0]["value"]["op"], "send");
        assert_eq!(buttons[0]["value"]["path"], "/tmp/proj/index.html");
        assert!(
            buttons.iter().all(|b| b["text"]["content"] != "发为文件"),
            "one transfer action, named for the page: {text}"
        );
    }

    /// `.htm` and a differently-cased `.HTML` take the same lane; every other
    /// text file keeps the 「发为文件」 row exactly as it was.
    #[test]
    fn only_html_and_htm_take_the_page_lane() {
        for (name, ext) in [("/tmp/p/x.htm", "htm"), ("/tmp/p/x.HTML", "HTML")] {
            let card = build_viewer_card(&key(), view(name, ViewerKind::Text, Some(ext), "<p>x</p>\n"));
            assert_eq!(
                card_buttons(&card)[0]["text"]["content"],
                "🌐 预览网页",
                "{name} leads with the page preview"
            );
        }
        // A page too large to preview (>8 MB) opens straight into the File
        // Message lane; when that send has not landed, the page's transfer
        // still leads — the lane spans both text kinds, not just `Text`, and
        // this is the `TextTooLarge` arm `needs_html_page_lane` matches.
        let mut big = view("/tmp/p/huge.html", ViewerKind::TextTooLarge, Some("html"), "");
        big.size = 9 * 1024 * 1024;
        big.lane = Some(ViewerFileLane {
            mime: "text/plain".into(),
            name: "huge.html".into(),
            size: big.size,
            delivery: FileDelivery::Undelivered,
            content_identity: None,
            embedded_image_key: None,
            rich_message_id: None,
            refresh_failed: false,
        });
        let too_large = build_viewer_card(&key(), big);
        let text = card_text(&too_large);
        assert!(text.contains("文本（过大，未预览）"), "{text}");
        assert_eq!(card_buttons(&too_large)[0]["text"]["content"], "🌐 预览网页");
        assert_eq!(card_buttons(&too_large)[0]["value"]["op"], "send");

        // The lane needs a TEXT kind: an `.html` whose BYTES are not text is a
        // binary, and keeps the ordinary transfer — §6's content-decides rule
        // is not overridden by a page-named file (#774).
        let binary = build_viewer_card(
            &key(),
            with_lane(
                view("/tmp/p/blob.html", ViewerKind::Binary, Some("html"), ""),
                "application/octet-stream",
                "blob.html",
                4,
                FileDelivery::Undelivered,
            ),
        );
        let text = card_text(&binary);
        assert!(
            card_buttons(&binary)
                .iter()
                .any(|b| b["text"]["content"] == "发为文件"),
            "an .html-NAMED binary keeps the ordinary transfer: {text}"
        );

        let plain = build_viewer_card(
            &key(),
            view("/tmp/p/notes.txt", ViewerKind::Text, Some("txt"), "plain\n"),
        );
        let text = card_text(&plain);
        assert_eq!(card_buttons(&plain)[0]["text"]["content"], "🔄 重新读取");
        assert!(
            card_buttons(&plain)
                .iter()
                .any(|b| b["text"]["content"] == "发为文件"),
            "the ordinary transfer is unchanged: {text}"
        );
    }

    /// #781: a markdown file OPENS on its fenced source — the card's default for
    /// every text file — and carries 「📖 渲染预览」 as the FIRST button. The
    /// toggle is stateless: its payload names the target view, the same carriage
    /// every viewer rebuild control uses.
    #[test]
    fn a_markdown_file_opens_on_its_source_and_offers_the_render() {
        let card = build_viewer_card(
            &key(),
            view(
                "/tmp/proj/notes.md",
                ViewerKind::Text,
                Some("md"),
                "# hi\n\nbody\n",
            ),
        );
        let text = card_text(&card);
        assert!(
            text.contains("```markdown"),
            "the default view is the source: {text}"
        );
        assert_eq!(preview_blocks(&card).len(), 1, "one fenced block: {text}");

        let buttons = card_buttons(&card);
        assert_eq!(buttons[0]["text"]["content"], "📖 渲染预览");
        assert_eq!(buttons[0]["value"]["action"], "file");
        assert_eq!(buttons[0]["value"]["op"], "view");
        assert_eq!(buttons[0]["value"]["viewer_view"], "rendered");
        assert_eq!(buttons[0]["value"]["path"], "/tmp/proj/notes.md");
        assert_eq!(buttons[0]["value"]["chat_id"], "chat_1");
        assert_eq!(buttons[0]["value"]["thread_id"], "chat_1");
        // The transfer is untouched: a markdown file still has its File Message
        // — the COMPLETE, uncapped render.
        assert!(
            buttons.iter().any(|b| b["text"]["content"] == "发为文件"),
            "the file transfer stays: {text}"
        );
    }

    /// #781: an explicit Rendered view renders the text — one `markdown`
    /// element, no fence — and offers the source back; the toggle's two halves
    /// are each other's inverse.
    #[test]
    fn an_explicit_rendered_view_renders_the_text_and_offers_the_source() {
        let mut card_view = view(
            "/tmp/proj/notes.md",
            ViewerKind::Text,
            Some("md"),
            "# hi\n\nbody\n",
        );
        card_view.view = Some(ViewerView::Rendered);
        let card = build_viewer_card(&key(), card_view);
        let text = card_text(&card);
        assert!(text.contains("# hi"), "the rendered text renders: {text}");
        assert!(
            preview_blocks(&card).is_empty(),
            "no fence on the rendered view: {text}"
        );

        let button = card_buttons(&card)
            .into_iter()
            .find(|b| b["value"]["op"] == "view")
            .unwrap_or_else(|| panic!("the view toggle is offered: {text}"));
        assert_eq!(button["text"]["content"], "查看源码");
        assert_eq!(button["value"]["viewer_view"], "source");
        assert_eq!(
            button["value"]["page"], 1,
            "the toggle carries the page: {button}"
        );
    }

    /// #781: `mark`/`MARKDOWN` (and any case) offer the render — and the
    /// extension still never decides the KIND: a markdown-NAMED binary keeps the
    /// ordinary row (§6).
    #[test]
    fn only_markdown_extensions_offer_the_render() {
        for (name, ext) in [("/tmp/p/x.mark", "mark"), ("/tmp/p/x.MARKDOWN", "MARKDOWN")] {
            let card = build_viewer_card(&key(), view(name, ViewerKind::Text, Some(ext), "# x\n"));
            assert_eq!(
                card_buttons(&card)[0]["text"]["content"],
                "📖 渲染预览",
                "{name} offers the rendered view"
            );
        }
        let binary = build_viewer_card(
            &key(),
            with_lane(
                view("/tmp/p/blob.md", ViewerKind::Binary, Some("md"), ""),
                "application/octet-stream",
                "blob.md",
                4,
                FileDelivery::Undelivered,
            ),
        );
        let text = card_text(&binary);
        assert!(
            card_buttons(&binary).iter().all(|b| b["value"]["op"] != "view"),
            "a .md-NAMED binary offers no render: {text}"
        );
    }

    /// #781: a render the card cannot hold is not offered at all — no toggle,
    /// the source view exactly as before, and the complete render left to the
    /// File Message's client preview.
    #[test]
    fn a_markdown_render_over_the_budget_is_not_offered() {
        let body: String = (0..4_000)
            .map(|i| format!("line {i}: {}\n", "y".repeat(64)))
            .collect();
        let card = build_viewer_card(
            &key(),
            view("/tmp/proj/huge.md", ViewerKind::Text, Some("md"), &body),
        );
        let text = card_text(&card);
        assert!(
            card_buttons(&card).iter().all(|b| b["value"]["op"] != "view"),
            "no toggle past the budget: {text}"
        );
        assert!(has_pager(&card), "the source view pages as before: {text}");

        // An explicit Rendered on a file that cannot render is not honoured: the
        // card falls back to source rather than shipping a broken render.
        let mut forced = view("/tmp/proj/huge.md", ViewerKind::Text, Some("md"), &body);
        forced.view = Some(ViewerView::Rendered);
        let forced_card = build_viewer_card(&key(), forced);
        assert!(
            preview_blocks(&forced_card).len() == 1,
            "a render that does not fit still falls back to source: {}",
            card_text(&forced_card)
        );
    }

    /// #781: the shape a long markdown file opens on — the render FITS (a
    /// 500-backtick fence run makes only the fenced SOURCE outgrow the card), so
    /// the source view pages while 「📖 渲染预览」 is still offered, and the
    /// rendered view it switches to is one element with no pager.
    #[test]
    fn a_long_markdown_opens_on_a_paged_source_that_still_offers_its_render() {
        // The rendered view clamps the 500-tick run to a tiny empty block while
        // the capped source fence plus the long line pushes the fenced SOURCE
        // over the preview budget.
        let body = format!("{}\n{}\n", "`".repeat(500), "x".repeat(20_500));

        let card = build_viewer_card(
            &key(),
            view("/tmp/proj/paged.md", ViewerKind::Text, Some("md"), &body),
        );
        assert!(has_pager(&card), "the source view pages: {}", card_text(&card));
        assert!(
            card_buttons(&card).iter().any(|b| b["value"]["op"] == "view"),
            "the render fits, so it is still offered: {}",
            card_text(&card)
        );

        let mut rendered_view = view("/tmp/proj/paged.md", ViewerKind::Text, Some("md"), &body);
        rendered_view.view = Some(ViewerView::Rendered);
        let rendered = build_viewer_card(&key(), rendered_view);
        assert!(
            !card_text(&rendered).contains("```markdown") && !has_pager(&rendered),
            "the rendered view is one element with no pager: {}",
            card_text(&rendered)
        );
    }

    /// #781: the toggle carries the whole stateless carriage — the browse
    /// listing it must return to, the session path scope and the lane — so a
    /// rebuild from it renders the same card, its way back intact.
    #[test]
    fn the_view_toggle_carries_the_listing_the_scope_and_the_lane() {
        let mut card_view = view("/tmp/proj/notes.md", ViewerKind::Text, Some("md"), "# hi\n");
        card_view.content_identity = Some(42);
        card_view.session_dir = Some("/tmp/proj");
        card_view.return_to = Some(BrowseView {
            dir: "/tmp/proj",
            show_hidden: true,
            keyword: "no",
            page: 2,
        });
        card_view.lane = Some(ViewerFileLane {
            mime: "text/markdown".into(),
            name: "notes.md".into(),
            size: 5,
            delivery: FileDelivery::Undelivered,
            content_identity: Some(42),
            embedded_image_key: None,
            rich_message_id: None,
            refresh_failed: false,
        });
        let card = build_viewer_card(&key(), card_view);
        let button = card_buttons(&card)
            .into_iter()
            .find(|b| b["value"]["op"] == "view")
            .expect("the view toggle");
        let value = &button["value"];
        assert_eq!(value["return_dir"], "/tmp/proj");
        assert_eq!(value["return_show_hidden"], "true");
        assert_eq!(value["return_keyword"], "no");
        assert_eq!(value["return_page"], "2");
        assert_eq!(value["session_dir"], "/tmp/proj");
        assert_eq!(value["viewer_file_identity"], "42");
        assert_eq!(value["viewer_lane_content_identity"], "42");
        assert_eq!(value["viewer_lane_mime"], "text/markdown");
        assert_eq!(value["viewer_lane_delivery"], "undelivered");
    }

    /// #781's counterexample was a table the sanitizer fenced with a fence
    /// sized to the table's own 19,000-backtick row, so `clean` could outgrow
    /// the budget on a file whose raw text fit. Fence runs are clamped before
    /// the fence is chosen (#1309), so the same file now renders: the fit is
    /// still measured on the sanitizer's OWN output, it just no longer inflates.
    #[test]
    fn a_table_with_a_degenerate_run_still_passes_the_render_fit() {
        let ticks = "`".repeat(19_000);
        let mut body = format!("| h | v |\n| - | - |\n| {ticks} | x |\n");
        for i in 0..MAX_TABLE_ROWS + 1 {
            body.push_str(&format!("| r{i} | y |\n"));
        }
        let card = build_viewer_card(
            &key(),
            view("/tmp/proj/wide.md", ViewerKind::Text, Some("md"), &body),
        );
        let text = card_text(&card);
        assert!(
            card_buttons(&card).iter().any(|b| b["value"]["op"] == "view"),
            "the clamped render offers its toggle: {text}"
        );
        let json_len = serde_json::to_string(&card).unwrap().len();
        assert!(
            json_len < MAX_CARD_JSON_CHARS,
            "no page ships a rejected card: {json_len}"
        );
    }

    /// #781: a re-read and a transfer each PATCH the viewer they were clicked
    /// on, so both payloads carry the view the reader chose — dropping either
    /// carriage resets an explicit Rendered view to the default source.
    #[test]
    fn the_reread_and_transfer_payloads_carry_the_chosen_view() {
        let mut card_view = view("/tmp/proj/notes.md", ViewerKind::Text, Some("md"), "# hi\n");
        card_view.view = Some(ViewerView::Rendered);

        let reread = reread_value(&key(), &card_view);
        assert_eq!(reread["op"], "reread");
        assert_eq!(reread["viewer_view"], "rendered", "{reread}");

        let transfer = transfer_value(&key(), &card_view);
        assert_eq!(transfer["op"], "send");
        assert_eq!(transfer["viewer_view"], "rendered", "{transfer}");

        // A card on the default carries nothing: its rebuilds re-decide it.
        let plain = view("/tmp/proj/notes.md", ViewerKind::Text, Some("md"), "# hi\n");
        assert!(reread_value(&key(), &plain).get("viewer_view").is_none());
        assert!(transfer_value(&key(), &plain).get("viewer_view").is_none());
    }

    /// #774, deliver-once: once the page's bytes went out as a File Message the
    /// card offers no second send. The PAGE label's own guard is the leads test
    /// above — this one pins the delivered half of it, which the shared
    /// delivered-bytes predicate would satisfy for any kind.
    #[test]
    fn a_delivered_html_page_drops_the_page_send() {
        let card = build_viewer_card(
            &key(),
            with_lane(
                view(
                    "/tmp/p/index.html",
                    ViewerKind::Text,
                    Some("html"),
                    "<h1>x</h1>\n",
                ),
                "text/plain",
                "index.html",
                10,
                FileDelivery::SentAsFile,
            ),
        );
        let text = card_text(&card);
        assert!(text.contains("已发送为文件消息"), "{text}");
        assert!(
            card_buttons(&card)
                .iter()
                .all(|b| b["text"]["content"] != "🌐 预览网页"),
            "no second send: {text}"
        );

        // An ambiguous send follows the same predicate: no retry, and no note
        // wording to keep in step with it.
        let unknown = build_viewer_card(
            &key(),
            with_lane(
                view(
                    "/tmp/p/index.html",
                    ViewerKind::Text,
                    Some("html"),
                    "<h1>x</h1>\n",
                ),
                "text/plain",
                "index.html",
                10,
                FileDelivery::FileSendOutcomeUnknown,
            ),
        );
        assert!(
            card_buttons(&unknown)
                .iter()
                .all(|b| b["text"]["content"] != "🌐 预览网页"),
            "an ambiguous send is not retried: {}",
            card_text(&unknown)
        );
    }

    /// #741, deliver-once: a preview that LANDED as its own message carries no
    /// 「发为文件」 — the content is already delivered, so the button would
    /// deliver the same file a second time. Rich Text carries only the rendered
    /// preview, so the original-byte transfer remains available.
    #[test]
    fn a_landed_rich_text_overflow_keeps_the_original_file_transfer() {
        let mut landed = view(
            "/tmp/proj/people.csv",
            ViewerKind::Delimited,
            Some("csv"),
            "name,age\nann,3\n",
        );
        landed.overflowed = true;
        landed.lane = Some(ViewerFileLane {
            mime: "text/csv".to_string(),
            name: "people.csv".to_string(),
            size: 15,
            delivery: FileDelivery::SentAsRichText,
            content_identity: None,
            embedded_image_key: None,
            rich_message_id: Some("om_rich".into()),
            refresh_failed: false,
        });
        let card = build_viewer_card(&key(), landed);
        let text = card_text(&card);
        assert!(
            text.contains("已发送为富文本消息"),
            "the tracking line says where the content went: {text}"
        );
        assert!(
            card_buttons(&card)
                .iter()
                .any(|b| b["text"]["content"] == "发为文件"),
            "Rich Text carries a preview, not the original bytes: {text}"
        );

        // The same lane, undelivered: the truncated preview, its cut note and
        // the rescue button stay, with the tracking line stating the content
        // did not land.
        let mut failed = view(
            "/tmp/proj/people.csv",
            ViewerKind::Delimited,
            Some("csv"),
            "name,age\nann,3\n",
        );
        failed.lane = Some(ViewerFileLane {
            mime: "text/csv".to_string(),
            name: "people.csv".to_string(),
            size: 15,
            delivery: FileDelivery::Undelivered,
            content_identity: None,
            embedded_image_key: None,
            rich_message_id: None,
            refresh_failed: false,
        });
        let card = build_viewer_card(&key(), failed);
        let text = card_text(&card);
        assert!(text.contains("| ann | 3 |"), "the preview stays: {text}");
        assert!(text.contains("未发送"), "the miss is stated: {text}");
        assert!(
            !text.contains("富文本"),
            "no claim to a lane that did not land: {text}"
        );
        assert!(
            card_buttons(&card)
                .iter()
                .any(|b| b["text"]["content"] == "发为文件"),
            "the rescue button stays when nothing landed: {text}"
        );
    }

    #[test]
    fn every_viewer_lane_keeps_file_transfer_except_an_already_sent_file_message() {
        let carries_transfer = |view| {
            card_buttons(&build_viewer_card(&key(), view))
                .iter()
                .any(|button| button["text"]["content"] == "发为文件")
        };

        let text = view("/tmp/notes.txt", ViewerKind::Text, Some("txt"), "notes");
        assert!(carries_transfer(text), "text previews need original bytes");

        let mut csv = view(
            "/tmp/people.csv",
            ViewerKind::Delimited,
            Some("csv"),
            "name,age\nann,3\n",
        );
        csv.overflowed = true;
        csv.lane = Some(ViewerFileLane {
            mime: "text/csv".into(),
            name: "people.csv".into(),
            size: 15,
            delivery: FileDelivery::SentAsRichText,
            content_identity: None,
            embedded_image_key: None,
            rich_message_id: Some("om_rich".into()),
            refresh_failed: false,
        });
        assert!(carries_transfer(csv), "Rich Text is not the original file");

        let image = with_lane(
            view("/tmp/shot.png", ViewerKind::Image, Some("png"), ""),
            "image/png",
            "shot.png",
            8,
            FileDelivery::Embedded {
                image_key: "img_shot".into(),
            },
        );
        assert!(carries_transfer(image), "the embedded image is still a preview");

        let binary = with_lane(
            view("/tmp/archive.bin", ViewerKind::Binary, Some("bin"), ""),
            "application/octet-stream",
            "archive.bin",
            8,
            FileDelivery::SentAsFile,
        );
        assert!(
            !carries_transfer(binary),
            "the File Message already carries the original bytes"
        );
    }

    /// A preview longer than the card can hold pages by lines through the
    /// shared pager instead of being cut (#740) — still within the card
    /// budget, still one closed fence per element, and the pager reports the
    /// preview's true line total (#741 owns the structural-overflow lane).
    #[test]
    fn a_long_preview_pages_within_the_card_budget() {
        let body = "let x = 1;\n".repeat(40_000);
        let card = build_viewer_card(&key(), view("/tmp/huge.rs", ViewerKind::Text, Some("rs"), &body));
        let json_len = serde_json::to_string(&card).unwrap().len();
        assert!(
            json_len < MAX_CARD_JSON_CHARS,
            "the card must fit its own budget: {json_len}"
        );
        let text = card_text(&card);
        assert!(text.contains("```rust"), "the window still renders a block");
        assert!(!text.contains("已截断"), "paging replaced the budget cut: {text}");
        assert!(
            text.contains("共 40000 个"),
            "the pager reports the preview's true line total: {text}"
        );
        assert!(
            card_buttons(&card)
                .iter()
                .any(|b| b["text"]["content"] == "下一页" && b["value"]["op"] == "page"),
            "the pager flips: {text}"
        );

        // Every fenced element is closed, so no element leaves a fence open.
        for element in card["body"]["elements"].as_array().unwrap() {
            if let Some(content) = element["content"].as_str()
                && content.starts_with("```")
            {
                assert_eq!(
                    content.matches("```").count(),
                    2,
                    "one window per element, each fence closed"
                );
            }
        }

        // An out-of-range page lands on the last page, never an empty card.
        let mut last = view("/tmp/huge.rs", ViewerKind::Text, Some("rs"), &body);
        last.page = usize::MAX;
        let card = build_viewer_card(&key(), last);
        let text = card_text(&card);
        assert!(
            text.contains("```rust") && text.contains("let x = 1;"),
            "the clamped last page still shows lines: {text}"
        );
    }

    /// A minified one-liner — a single line past a page's budget — is
    /// char-split across pages, and every page still fits the card: no window
    /// ever breaks the budget, however the bytes run together.
    #[test]
    fn an_overlong_line_pages_without_breaking_the_card_budget() {
        let line = "x".repeat(30_000);
        let mut first = view("/tmp/bundle.min.js", ViewerKind::Text, Some("js"), &line);
        first.page = 1;
        let card = build_viewer_card(&key(), first);
        let json_len = serde_json::to_string(&card).unwrap().len();
        assert!(
            json_len < MAX_CARD_JSON_CHARS,
            "the first window must fit its own budget: {json_len}"
        );
        let text = card_text(&card);
        assert!(
            !text.contains("已截断"),
            "even one line pages instead of being cut: {text}"
        );
        assert!(
            text.contains("共 1 个"),
            "the pager still reports the true line total: {text}"
        );

        let mut second = view("/tmp/bundle.min.js", ViewerKind::Text, Some("js"), &line);
        second.page = 2;
        let card = build_viewer_card(&key(), second);
        let json_len = serde_json::to_string(&card).unwrap().len();
        assert!(
            json_len < MAX_CARD_JSON_CHARS,
            "the second window must fit too: {json_len}"
        );
        assert!(
            card_text(&card).contains('x'),
            "the split line continues on the next page"
        );
    }

    /// #769: a preview that fits the card's JSON budget renders as ONE fenced
    /// block — never one element per raw chunk — so no line is cut at a
    /// character boundary and the fence appears exactly once. Both fixtures are
    /// ones the OLD per-chunk render split (two elements just past 4,000 chars,
    /// seven near 17.7 KB, measured on 6f45e61a), so a one-element card is a
    /// shape that render could not produce — reverting the arm fails this test.
    #[test]
    fn a_fitting_text_preview_renders_one_whole_block() {
        for lines in [160usize, 660] {
            let body: String = (0..lines)
                .map(|i| format!("line {i}: {}\n", "x".repeat(16)))
                .collect();
            assert!(
                body.len() >= 4_000
                    && clip::clip(&body)
                        .split(budget::SurfaceBudget::plain(OLD_PREVIEW_CHUNK_CHARS))
                        .len()
                        >= 2,
                "{lines} lines: a 4000-char file the old per-chunk render split, got {} chars",
                body.len()
            );
            let card = build_viewer_card(
                &key(),
                view("/tmp/notes.txt", ViewerKind::Text, Some("txt"), &body),
            );
            let json_len = serde_json::to_string(&card).unwrap().len();
            assert!(
                json_len < MAX_CARD_JSON_CHARS,
                "{lines} lines: the card fits its own budget: {json_len}"
            );
            let blocks = preview_blocks(&card);
            assert_eq!(
                blocks.len(),
                1,
                "{lines} lines: exactly one preview element: {blocks:#?}"
            );
            let block = blocks[0];
            assert_eq!(
                block.matches("```").count(),
                2,
                "{lines} lines: one fence, closed once: {block}"
            );
            assert!(
                block.contains(&body),
                "{lines} lines: the preview carries every line whole, no character cut"
            );
            assert!(!has_pager(&card), "{lines} lines: one block needs no pager");
            assert_eq!(
                detect_structural_overflow(ViewerKind::Text, Some("txt"), &body),
                None,
                "{lines} lines: a text preview never takes the Rich Text / File lane"
            );
        }
    }

    /// #769: past the card's preview budget the preview pages by LINES — one
    /// closed fenced block per page, the flip moving to the next window — and a
    /// whole line is never split to make a page fit. The paged path itself is
    /// #740's and unchanged by #769 (measured byte-identical on 6f45e61a), so
    /// this pins the pager's SHAPE; the assertions that discriminate the change
    /// are the one-block ones above.
    #[test]
    fn a_text_preview_past_the_budget_pages_one_block_per_page() {
        let body: String = (0..8_000)
            .map(|i| format!("line {i}: {}\n", "y".repeat(64)))
            .collect();
        let page_card = |page: usize| {
            let mut card = view("/tmp/big.txt", ViewerKind::Text, Some("txt"), &body);
            card.page = page;
            build_viewer_card(&key(), card)
        };
        let first = page_card(1);
        assert!(has_pager(&first), "the pager appears past the budget");
        assert_eq!(preview_blocks(&first).len(), 1, "one block on page 1");
        assert!(
            card_text(&first).contains("共 8000 个"),
            "the pager reports the preview's true line total"
        );
        assert!(
            card_buttons(&first).iter().any(|button| {
                button["text"]["content"] == "下一页"
                    && button["value"]["op"] == "page"
                    && button["value"]["page"] == 2
            }),
            "the flip targets the next page"
        );

        let second = page_card(2);
        assert_eq!(preview_blocks(&second).len(), 1, "one block on page 2");
        let (first_block, second_block) = (preview_blocks(&first)[0], preview_blocks(&second)[0]);
        assert_ne!(first_block, second_block, "the flip moves the window");
        // Page 2's pager flips both ways: back to 1, on to 3.
        let page2_buttons = card_buttons(&second);
        assert!(
            page2_buttons.iter().any(|button| {
                button["text"]["content"] == "上一页"
                    && button["value"]["page"] == 1
                    && button["disabled"] == false
            }),
            "page 2 can go back to page 1"
        );
        assert!(
            page2_buttons
                .iter()
                .any(|button| { button["text"]["content"] == "下一页" && button["value"]["page"] == 3 }),
            "page 2 can go on to page 3"
        );
        assert!(
            card_text(&second).contains("第 2/"),
            "the indicator names the page that is shown"
        );
        for block in [first_block, second_block] {
            assert_eq!(block.matches("```").count(), 2, "a closed fence: {block}");
            // The window cuts on line boundaries: everything it shows is a
            // whole line of the file.
            for line in block.lines().skip(1).take_while(|line| *line != "```") {
                assert!(
                    body.lines().any(|source| source == line),
                    "a whole source line: {line}"
                );
            }
        }
        for card in [&first, &second] {
            let json_len = serde_json::to_string(card).unwrap().len();
            assert!(
                json_len < MAX_CARD_JSON_CHARS,
                "every page fits the card budget: {json_len}"
            );
        }
    }

    /// #769: the two shapes meet at the card's preview budget. The last text
    /// whose single block fits the budget renders whole with no pager; one
    /// character more takes the pager — the boundary is asserted against the
    /// budget itself, never loosened to a vague "large enough".
    #[test]
    fn text_shapes_flip_exactly_at_the_preview_budget() {
        let (whole, paged) = whole_and_paged_boundary();
        // The same accounting the render charges: the fenced block's serialized
        // length plus the element wrapper — so the flip is pinned to the
        // documented budget, not to whatever the render happens to do.
        let lang = language_token(Some("txt"));
        let cost = |len: usize| serialized_len(&fenced_code(&"x".repeat(len), Some(lang))) + 128;
        assert!(
            cost(whole) <= PREVIEW_JSON_BUDGET,
            "the last whole preview fits the budget: {} > {PREVIEW_JSON_BUDGET}",
            cost(whole)
        );
        assert!(
            cost(paged) > PREVIEW_JSON_BUDGET,
            "one character more is past it: {} <= {PREVIEW_JSON_BUDGET}",
            cost(paged)
        );

        let card_of = |len: usize| {
            build_viewer_card(
                &key(),
                view("/tmp/notes.txt", ViewerKind::Text, Some("txt"), &"x".repeat(len)),
            )
        };
        let last = card_of(whole);
        assert_eq!(
            preview_blocks(&last).len(),
            1,
            "the last whole preview is one block"
        );
        assert!(!has_pager(&last), "…with no pager");
        let first = card_of(paged);
        assert_eq!(preview_blocks(&first).len(), 1, "each page is one block");
        assert!(has_pager(&first), "the pager starts exactly here");
        for len in [whole, paged] {
            let json_len = serde_json::to_string(&card_of(len)).unwrap().len();
            assert!(
                json_len < MAX_CARD_JSON_CHARS,
                "{len} chars fit the card budget: {json_len}"
            );
        }
    }

    /// #772: a path longer than the constant frame reserve must not push an
    /// at-budget preview past the card limit. The naming block and every
    /// button payload repeat the resolved path, so the old fixed reserve was
    /// breached at ~600 characters and Feishu rejected the whole card. The
    /// build measures the assembled card and re-cuts the preview against what
    /// its own frame spends — so the preview stays (paged, never dropped) and
    /// the card fits.
    #[test]
    fn a_long_path_keeps_an_at_budget_preview_within_the_card() {
        let path = format!("/tmp/{}/notes.txt", "p".repeat(1_500));
        // ~20,000 chars over 200 whole lines: near the nominal preview budget
        // (one block) before the frame is priced.
        let text = format!("{}\n", "x".repeat(99)).repeat(200);
        assert_eq!(text.len(), 20_000);

        let card = build_viewer_card(&key(), view(&path, ViewerKind::Text, Some("txt"), &text));
        let json_len = serde_json::to_string(&card).unwrap().len();
        assert!(
            json_len < MAX_CARD_JSON_CHARS,
            "a {}-char path must not break the card limit: {json_len}",
            path.len()
        );
        assert_eq!(preview_blocks(&card).len(), 1, "the preview survives");
        assert!(has_pager(&card), "the tighter budget pages, never drops");
        assert!(
            card_text(&card).contains(&path),
            "the naming block still names the resolved path"
        );

        // A whole preview that fits at the nominal budget is left exactly
        // alone: no pager appears just because the frame is large — the frame
        // plus the element it actually emitted is what must fit. 15,000 chars
        // is past a naive frame-derived budget yet still fits the card.
        let small = "x".repeat(15_000);
        let fitting = build_viewer_card(&key(), view(&path, ViewerKind::Text, Some("txt"), &small));
        assert!(
            !has_pager(&fitting),
            "a fitting whole preview on the same long path stays whole"
        );
        assert!(serde_json::to_string(&fitting).unwrap().len() < MAX_CARD_JSON_CHARS);

        // The reader's explicit rendered view survives too: the render is one
        // whole element, so a frame that fits must not withdraw it (#772).
        let markdown = format!("# hi\n\n{}", "word ".repeat(3_000));
        let markdown_path = format!("/tmp/{}/notes.md", "p".repeat(1_500));
        let mut rendered = view(&markdown_path, ViewerKind::Text, Some("md"), &markdown);
        rendered.view = Some(ViewerView::Rendered);
        let rendered_card = build_viewer_card(&key(), rendered);
        assert!(
            preview_blocks(&rendered_card).is_empty(),
            "the rendered body still renders (no fence)"
        );
        assert!(
            card_buttons(&rendered_card)
                .iter()
                .any(|button| button["value"]["op"] == "view"),
            "the source toggle is still offered"
        );
        assert!(serde_json::to_string(&rendered_card).unwrap().len() < MAX_CARD_JSON_CHARS);
    }

    /// #772: the reserve was a viewer-wide assumption, so the delimited lane
    /// was exposed the same way. A long path re-prices the table too: rows cut
    /// against the measured budget, the cut stated, the card still valid.
    #[test]
    fn a_long_path_keeps_an_at_budget_table_within_the_card() {
        let path = format!("/tmp/{}/table.csv", "p".repeat(1_500));
        let header = (0..MAX_PREVIEW_COLUMNS)
            .map(|i| format!("c{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let row = (0..MAX_PREVIEW_COLUMNS)
            .map(|_| "y".repeat(MAX_CELL_CHARS))
            .collect::<Vec<_>>()
            .join(",");
        let csv = format!(
            "{header}\n{}",
            std::iter::repeat_n(row, 30).collect::<Vec<_>>().join("\n")
        );

        let card = build_viewer_card(&key(), view(&path, ViewerKind::Delimited, Some("csv"), &csv));
        let json_len = serde_json::to_string(&card).unwrap().len();
        assert!(
            json_len < MAX_CARD_JSON_CHARS,
            "a {}-char path must not break the card limit: {json_len}",
            path.len()
        );
        let text = card_text(&card);
        assert!(text.contains("| c0"), "the table still renders: {text}");
        assert!(
            text.contains("预算不足"),
            "the tighter budget's row cut is stated: {text}"
        );

        // A delimited file with NO rows (whitespace only) is still a preview
        // element: its block answers to the same budget, so a long path pages
        // it instead of shipping an oversized card.
        let blanks = "\n".repeat(40_000);
        let card = build_viewer_card(&key(), view(&path, ViewerKind::Delimited, Some("csv"), &blanks));
        let json_len = serde_json::to_string(&card).unwrap().len();
        assert!(
            json_len < MAX_CARD_JSON_CHARS,
            "a no-row delimited preview on a long path must fit: {json_len}"
        );
        assert!(has_pager(&card), "the block pages rather than overflowing");
    }

    /// #772: the budget is derived from the frame measured on PAGE 1, so every
    /// flip builds the same window set. Pricing each page's own card would make
    /// the page count move with the page being read — a "下一页" click could be
    /// clamped back onto its own page, or skip a page of lines.
    #[test]
    fn a_long_path_pages_the_same_windows_on_every_flip() {
        let path = format!("/tmp/{}/notes.txt", "p".repeat(1_500));
        let text = format!("{}\n", "x".repeat(99)).repeat(200);
        let card_for = |page: usize| {
            let mut view = view(&path, ViewerKind::Text, Some("txt"), &text);
            view.page = page;
            build_viewer_card(&key(), view)
        };

        let first = card_for(1);
        assert!(has_pager(&first), "the long path still pages");
        let text = card_text(&first);
        let total: usize = text
            .lines()
            .find_map(|line| line.split("第 1/").nth(1))
            .and_then(|rest| rest.split(' ').next())
            .and_then(|count| count.parse().ok())
            .unwrap_or_else(|| panic!("the pager names the page count: {text}"));
        assert!(total > 1, "the fixture spans more than one page: {total}");

        let mut windows = Vec::new();
        for page in 1..=total {
            let card = card_for(page);
            let text = card_text(&card);
            assert!(
                text.contains(&format!("第 {page}/{total} 页")),
                "page {page} keeps the page count that page 1 named: {text}"
            );
            let json_len = serde_json::to_string(&card).unwrap().len();
            assert!(json_len < MAX_CARD_JSON_CHARS, "page {page} fits: {json_len}");
            windows.push(preview_blocks(&card)[0].to_string());
        }
        assert_ne!(windows[0], windows[1], "the windows move across flips");
    }

    /// #772: the lane lines and an embedded image have no preview share to
    /// re-cut, so the fix must not disturb them — their frame is the whole
    /// card, and at the issue's path length it fits.
    #[test]
    fn a_long_path_still_fits_the_no_preview_lanes() {
        let path = format!("/tmp/{}/shot.png", "p".repeat(1_500));
        let image = build_viewer_card(
            &key(),
            with_lane(
                view(&path, ViewerKind::Image, Some("png"), ""),
                "image/png",
                "shot.png",
                2048,
                FileDelivery::Embedded {
                    image_key: "img_v2_shot".into(),
                },
            ),
        );
        let binary = build_viewer_card(
            &key(),
            with_lane(
                view(&path, ViewerKind::Binary, Some("bin"), ""),
                "application/octet-stream",
                "shot.png",
                2048,
                FileDelivery::SentAsFile,
            ),
        );
        for card in [&image, &binary] {
            let json_len = serde_json::to_string(card).unwrap().len();
            assert!(
                json_len < MAX_CARD_JSON_CHARS,
                "a no-preview lane on a long path must fit: {json_len}"
            );
        }
        assert!(card_text(&image).contains("已内嵌"));
    }

    /// #741: the structural-overflow lane is chosen from the RENDERED
    /// structure, never from byte size — past the 49-row table cap today, and
    /// never for text: a preview past the card's own budget pages by lines
    /// instead (#740/#769). (A single-file preview renders a single table, so
    /// the card's five-table cap is unreachable here by construction.)
    #[test]
    fn structural_overflow_is_detected_from_the_rendered_structure() {
        // A table past the row cap overflows, whatever its byte size — by
        // exactly one row past it.
        let long_csv = format!(
            "h1,h2\n{}",
            (0..MAX_TABLE_ROWS + 1)
                .map(|i| format!("r{i},v{i}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert_eq!(
            detect_structural_overflow(ViewerKind::Delimited, Some("csv"), &long_csv),
            Some(StructuralOverflow::TableOverBudget {
                tables: 1,
                rows: MAX_TABLE_ROWS + 1,
            }),
            "one row past the 49-row cap takes the lane"
        );
        // Exactly at the cap fits.
        let at_cap = format!(
            "h1,h2\n{}",
            (0..MAX_TABLE_ROWS)
                .map(|i| format!("r{i},v{i}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert!(
            detect_structural_overflow(ViewerKind::Delimited, Some("csv"), &at_cap).is_none(),
            "a table within the row cap stays on the card"
        );
        // Text is paged regardless of its length; even a minified file stays in
        // the card lane.
        let many = "x".repeat(PREVIEW_JSON_BUDGET * 2);
        assert!(
            detect_structural_overflow(ViewerKind::Text, Some("txt"), &many).is_none(),
            "text past the card budget remains pageable"
        );
        let fitting = "y".repeat(PREVIEW_JSON_BUDGET - 1_000);
        assert!(
            detect_structural_overflow(ViewerKind::Text, Some("txt"), &fitting).is_none(),
            "a large block that fits the budget stays on the card"
        );
        // The byte lanes never take this lane.
        assert!(detect_structural_overflow(ViewerKind::Binary, Some("bin"), "x").is_none());
        assert!(detect_structural_overflow(ViewerKind::Image, Some("png"), "x").is_none());
        assert!(detect_structural_overflow(ViewerKind::TextTooLarge, Some("log"), "x").is_none());
    }

    /// #769: a text preview's length never triggers the structural-overflow
    /// lane — the old raw-chunk count used to suggest it might. The card's own
    /// budget decides between the two shapes (one block vs. the line pager),
    /// and the lane verdict is the same at, either side of, and far past it.
    #[test]
    fn text_size_never_triggers_structural_overflow() {
        let (whole, paged) = whole_and_paged_boundary();
        for len in [whole, paged, PREVIEW_JSON_BUDGET * 4] {
            assert_eq!(
                detect_structural_overflow(ViewerKind::Text, Some("txt"), &"x".repeat(len)),
                None,
                "{len} chars of text stays on the card"
            );
        }
    }

    /// #741: the Rich Text Message lane flips within one row of the documented
    /// 30 KB body cap — a delimited preview just under it carries the content
    /// intact, one row more takes no post body at all (the File lane owns it).
    #[test]
    fn the_rich_post_body_flips_within_one_row_of_the_cap() {
        // One wide column per row, so a single row costs ~1.4 KB and the flip
        // lands within one row of the cap rather than thousands of rows in.
        fn csv_rows(n: usize) -> String {
            let mut csv = String::from("h\n");
            for _ in 0..n {
                csv.push_str(&"x".repeat(1400));
                csv.push('\n');
            }
            csv
        }
        // Grow to the flip: the first row count whose body does not fit.
        let mut over = 0;
        while rich_post_md(ViewerKind::Delimited, Some("csv"), &csv_rows(over)).is_some() {
            over += 1;
        }
        assert!(over > 5, "the flip is a genuinely large table, got {over} rows");
        let under = over - 1;
        let md = rich_post_md(ViewerKind::Delimited, Some("csv"), &csv_rows(under))
            .expect("one row under the flip still fits");
        assert_eq!(
            md.lines().count(),
            under + 2,
            "the fitting body carries every row, none cut"
        );
        // The fitting body is JUST under the cap: its slack is less than one
        // row's own lane cost, so the flip is within one row of the budget.
        let posted_row = md.lines().nth(2).expect("first posted body row");
        assert!(
            posted_row.contains(&"x".repeat(1400)),
            "the posted row retains the full field"
        );
        let row_cost = serialized_len(posted_row) + 8;
        let slack = FEISHU_CARD_LIMIT_BYTES.saturating_sub(serialized_len(&md) + 128);
        assert!(
            slack < row_cost,
            "the fitting body is just under the cap ({slack} bytes of slack, one row costs {row_cost})"
        );
        assert!(
            rich_post_md(ViewerKind::Delimited, Some("csv"), &csv_rows(over)).is_none(),
            "one row more takes no post body"
        );
    }

    /// #741: the Rich Text Message carries the content intact — the full
    /// table, every row — while a body that would exceed the documented
    /// 30 KB cap takes no post body at all (it goes to the File lane).
    #[test]
    fn the_rich_post_body_carries_the_content_intact_within_the_cap() {
        let csv = format!(
            "name,age\n{}",
            (0..60)
                .map(|i| format!("r{i},{i}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let md = rich_post_md(ViewerKind::Delimited, Some("csv"), &csv)
            .expect("a 60-row small-cell table fits the post cap");
        assert!(md.contains("| name | age |"), "the header: {md}");
        assert!(md.contains("| r59 | 59 |"), "every row, none cut: {md}");

        // The rich lane has none of the preview's 120-character/20-column
        // limits. A long field and wide row in a structurally overflowing
        // table both survive intact while the whole post fits its real cap.
        let long = "x".repeat(1_400);
        let header = (0..25).map(|i| format!("c{i}")).collect::<Vec<_>>().join(",");
        let rows = (0..60)
            .map(|row| {
                let mut cells = (0..25).map(|col| format!("r{row}c{col}")).collect::<Vec<_>>();
                if row == 0 {
                    cells[0] = long.clone();
                }
                cells.join(",")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let wide = format!("{header}\n{rows}");
        let md = rich_post_md(ViewerKind::Delimited, Some("csv"), &wide)
            .expect("the full 25-column table fits the post cap");
        assert!(md.contains(&long), "the full long field is posted");
        assert!(md.contains("r59c24"), "the last column and row are posted");
        assert_eq!(md.lines().count(), 62, "header, separator, and all rows");
        // A body past the cap is no post body: the File lane owns it. Cells
        // are parser-bounded, so the overflow comes from ROWS — thousands of
        // them — and the build aborts past the cap instead of materializing
        // the whole table.
        let many_rows = format!(
            "name,age\n{}",
            (0..4_000)
                .map(|i| format!("r{i},{i}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert!(
            rich_post_md(ViewerKind::Delimited, Some("csv"), &many_rows).is_none(),
            "a post body past 30 KB does not take this lane"
        );
        // A text preview past the card budget never fits a post body either:
        // its bytes dwarf the same cap, so it goes to the File lane.
        let many = "x".repeat(PREVIEW_JSON_BUDGET * 2);
        assert!(rich_post_md(ViewerKind::Text, Some("txt"), &many).is_none());
        // ...while a fitting text preview has an intact post body by
        // construction (unused on open — it stays on the card).
        let md = rich_post_md(ViewerKind::Text, Some("rs"), "fn main() {}\n").expect("fits");
        assert!(md.contains("```rust") && md.contains("fn main() {}"), "{md}");
    }

    /// #741: the post content is one `md` message — the shape the generic
    /// reply path sends as `msg_type: "post"`.
    #[test]
    fn the_post_content_is_one_md_message() {
        let content = rich_post_content("hello");
        assert_eq!(content["zh_cn"]["content"][0][0]["tag"], "md");
        assert_eq!(content["zh_cn"]["content"][0][0]["text"], "hello");
    }
}
