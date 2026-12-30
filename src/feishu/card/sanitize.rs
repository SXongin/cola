//! Feishu card markdown hygiene.
//!
//! A card's rich-text element is not rendered as plain CommonMark: the
//! platform compiles it with its own parser, which recognizes Feishu tag
//! syntax (`<number_tag>`, `<link>`, `<at>`, …) and counts markdown tables per
//! card. Model-authored text can accidentally contain those constructs, and a
//! rejected card update fails forever — every flush re-sends the same JSON —
//! leaving the turn's card frozen on its last accepted state.
//!
//! [`CardMarkdown`] neutralizes the constructs cola knows the platform
//! rejects, leaving code untouched — fenced blocks and inline spans alike:
//!
//! - `<` outside a fenced code block and outside an inline code span becomes
//!   Feishu's documented escape `&#60;`, so a tag opener can never start a tag
//!   (in normal text the entity decodes back to `<` — visually identical). A
//!   code span's content passes through verbatim: the platform renders code
//!   literally and does not decode entities there, so an escape injected
//!   inside backticks is displayed as the escape itself (#519, observed
//!   2026-10-04 on a live card: `` `<read_file>` `` reached the reader as
//!   `&#60;read_file>`).
//!   The 2026-09-22 reason for escaping inside backticks (a tag still reached
//!   the parser once an earlier unclosed tag fragment changed the context) no
//!   longer applies: every `<` outside a well-formed code context stays
//!   escaped, and a span that does break the parser falls through to the
//!   fenced retry like any other rejection.
//! - a CommonMark autolink (`<https://…>`) becomes an explicit link
//!   (`[https://…](https://…)`) before the escape above can touch it (#1175).
//!   The platform decodes `&#60;` back to a literal `<`, which takes the
//!   autolink apart: the brackets become visible text and the trailing `>`
//!   joins the URL Feishu's bare-URL detection finds. Only a URI with a real
//!   scheme is rewritten, so the platform's own tags (`<link>`, `<at>`,
//!   `<number_tag>`) keep being escaped, and a span CommonMark's rule rejects
//!   falls back to the escape rather than a broken link. The label carries the
//!   URI's text with a markdown-significant character as its entity (`|`
//!   included, so a table cell keeps its shape), a character no URI grammar
//!   carries becomes its percent-encoded octet, and an unbalanced parenthesis
//!   in the destination is backslash-escaped — CommonMark resolves it to the
//!   same target. A `<uri>` that is already a link's destination
//!   (`[a](<https://x>)`, `[a]: <https://x>`) is normalized to a plain
//!   destination instead (#1235): Feishu does not implement CommonMark's
//!   angle-bracket form, so the escaped `<` decodes back to a bogus target and
//!   a tap opens an external app rather than the authored URL.
//! - markdown images outside code become plain links (an image key must be
//!   uploaded by the app; the model cannot hold one, so `![…](…)` is always an
//!   invalid key),
//! - markdown tables beyond the per-card budget or over the row cap are
//!   wrapped in a code fence, where Feishu counts no tables and no rows,
//! - a fence or blockquote indented under a list item is hoisted to column 0:
//!   the platform only recognises either at the start of a line, and silently
//!   drops the indented form from the delivered card (#1293),
//! - the numeric entities that neutralize markdown emphasis inside a span that
//!   must stay intact (the **Background Task Ledger**'s bold label): `&` becomes
//!   [`AMPERSAND_ESCAPE`] FIRST, then `*`/`_` become [`ASTERISK_ESCAPE`] /
//!   [`UNDERSCORE_ESCAPE`], so a label's own entity text is not decoded into a
//!   new construct and a command cannot close its `**…**` wrap.
//!
//! One instance is one card build: the table budget is per card, shared by
//! every element and panel the build emits.

use std::borrow::Cow;

use super::{budget, fenced_code};

/// Markdown tables Feishu accepts on one card, counted across the whole card
/// (elements and panels alike): a 6th table fails with `230099/11310 card
/// table number over limit` (measured 2026-09-22).
pub(crate) const MAX_CARD_TABLES: usize = 5;

/// Body rows one markdown table may carry (header and separator rows are not
/// counted): 50 body rows fail with `230099/11310 element exceeds the limit`;
/// 49 render (measured 2026-09-22).
pub(crate) const MAX_TABLE_ROWS: usize = 49;

/// Feishu's documented escape for a literal `<` in card markdown.
const LESS_THAN_ESCAPE: &str = "&#60;";

/// The numeric entity for a literal `*` in card markdown: Feishu decodes it
/// back to the character, so text can sit inside an emphasis span without
/// opening or closing one.
pub(crate) const ASTERISK_ESCAPE: &str = "&#42;";

/// The numeric entity for a literal `_` in card markdown — the emphasis
/// character's partner of [`ASTERISK_ESCAPE`].
pub(crate) const UNDERSCORE_ESCAPE: &str = "&#95;";

/// The numeric entity for a literal `&` in card markdown. Applied BEFORE
/// [`ASTERISK_ESCAPE`] / [`UNDERSCORE_ESCAPE`], so a piece of text carrying
/// entity syntax of its own (`&#42;`, `&amp;`) renders those characters
/// literally instead of being decoded into a construct.
pub(crate) const AMPERSAND_ESCAPE: &str = "&amp;";

/// A transcript-authored string's own `&` / `*` / `_` swapped for their
/// numeric entities, `&` first (see [`AMPERSAND_ESCAPE`]): the text renders
/// unchanged while it cannot seed a construct, close a `**…**` span or bleed
/// formatting into a neighbouring element. Shared by the ledger's bold label
/// and its activity fragment's tool name, and by the size reserve that must
/// cover both — so the escaping's cost has one owner.
pub(crate) fn escaped_entities(text: &str) -> String {
    text.replace('&', AMPERSAND_ESCAPE)
        .replace('*', ASTERISK_ESCAPE)
        .replace('_', UNDERSCORE_ESCAPE)
}

/// Sanitize a single markdown element for its own card — for one-shot cards
/// whose text never shares a table budget with other elements (notifications,
/// ack cards). A card that builds several model texts should thread one
/// [`CardMarkdown`] instead.
pub(crate) fn sanitize_markdown(text: &str) -> String {
    CardMarkdown::new().clean(text)
}

/// The JSON-string bytes the card will carry for `text`: the same per-line
/// content pass [`CardMarkdown::clean`] applies — an autolink becomes an
/// explicit link, a `<uri>` that is an authored link's destination becomes a
/// plain destination, an image collapses to a link, any other `<` becomes the
/// five-byte `&#60;` — applied first, then the text encoded as a JSON string
/// value by [`serde_json`] — so control characters (`\u0000` costs six),
/// quotes, backslashes and non-ASCII are measured by the encoder that will
/// write them, with no per-character table to keep in sync.
///
/// A pure function of the text. One deliberate over-charge keeps it an upper
/// bound, the safe side for a per-row cap or a splitter, which must never
/// under-charge what Feishu receives: a `<` inside a fenced code block is
/// charged its five-byte escape although the card renders it verbatim. The
/// sanitizer expansions that are NOT string-content substitutions stay outside
/// this measure: a table that outgrows its budget gains a code fence around it,
/// and the rejection fallback's fence grows with the chunk it wraps
/// ([`fenced_code`] uses one backtick more than the chunk's longest run) — each
/// is absorbed by the per-element wrapper constant the callers add on top, and
/// the element's own character cap bounds it.
pub(crate) fn serialized_len(text: &str) -> usize {
    let expanded = if text.contains('<') {
        expand_angle_brackets(text)
    } else {
        text.to_string()
    };
    serde_json::to_string(&expanded)
        .map(|quoted| quoted.len().saturating_sub(2))
        .unwrap_or_else(|_| expanded.len())
}

/// [`serialized_len`]'s content expansion: the same per-line pass
/// [`CardMarkdown::clean`] applies and the same cross-line link state it keeps,
/// so a `<uri>` that is already an authored link's destination is measured as
/// the plain destination the card carries, not as a duplicated link. Two
/// deliberate over-charges keep it an upper bound (the safe direction for a
/// size cap): a line inside a fenced block is charged `<` escapes though the
/// card renders it verbatim, and a table the card would fence is charged
/// escaped rows.
fn expand_angle_brackets(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut fence: Option<usize> = None;
    let mut destination_open = false;
    let mut label_carry = 0usize;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if let Some(open) = fence {
            out.push(line.replace('<', LESS_THAN_ESCAPE));
            if closes_fence(line, open) {
                fence = None;
            }
            destination_open = false;
            label_carry = 0;
            i += 1;
            continue;
        }
        if let Some(open) = opens_fence(line) {
            fence = Some(open);
            out.push(line.replace('<', LESS_THAN_ESCAPE));
            destination_open = false;
            label_carry = 0;
            i += 1;
            continue;
        }
        // A table is measured row by row, as [`CardMarkdown::clean`] escapes
        // its rows; a table the card would fence is still charged escaped
        // rows (an over-charge).
        if let Some(end) = table_end(&lines, i) {
            out.extend(lines[i..end].iter().map(|l| escape_line(l)));
            destination_open = false;
            label_carry = 0;
            i = end;
            continue;
        }
        out.push(escape_line_with(line, destination_open, label_carry));
        if line.trim().is_empty() {
            destination_open = false;
            label_carry = 0;
        } else {
            destination_open = opens_link_destination(line, label_carry);
            label_carry = label_depth(label_carry, line);
        }
        i += 1;
    }
    out.join("\n")
}

/// What the `<` at `at` expands to and the offset just past it: an autolink's
/// explicit link, or [`LESS_THAN_ESCAPE`] for a bare `<`. One owner for the
/// expansion in the card's own line pass.
fn angle_expansion(text: &str, at: usize) -> (Cow<'_, str>, usize) {
    match autolink_span(text, at) {
        Some((end, link)) => (Cow::Owned(link), end),
        None => (Cow::Borrowed(LESS_THAN_ESCAPE), at + 1),
    }
}

/// The markdown construction a delivered prefix leaves open at its cut point
/// (spec #561, ticket #563): what a tail that starts mid-construct must
/// re-establish to render as the content it continues.
enum OpenConstruct<'a> {
    /// A fenced code block opened with this many backticks and not closed.
    Fence { ticks: usize },
    /// A markdown table whose header (and, when the cut is past it, delimiter)
    /// the tail continues.
    Table {
        header: &'a str,
        delimiter: Option<&'a str>,
        /// The cut lands inside the header or the delimiter row itself, so the
        /// tail's first line completes that line: the lead must end at the cut,
        /// without a trailing newline, or the two halves render apart (#570).
        joins: bool,
    },
}

/// The construction `prefix` leaves open at its end, if any. A fence is
/// tracked line by line exactly as [`CardMarkdown::clean`] tracks it; a table
/// is recognised by its header/delimiter block ending on the prefix's last
/// non-blank line. A cut mid-line leaves that line a fragment, which the tail's
/// first line completes (see [`neutralize_tail`]).
fn open_construct(prefix: &str) -> Option<OpenConstruct<'_>> {
    let lines: Vec<&str> = prefix.split('\n').collect();
    let mut fence: Option<usize> = None;
    for line in &lines {
        match fence {
            Some(open) => {
                if closes_fence(line, open) {
                    fence = None;
                }
            }
            None => {
                if let Some(open) = opens_fence(line) {
                    fence = Some(open);
                }
            }
        }
    }
    if let Some(ticks) = fence {
        return Some(OpenConstruct::Fence { ticks });
    }
    // A table is "open" when its last non-blank line is a row of one. The
    // run of pipe lines is located, then the DELIMITER row inside it names the
    // header (the line above it) — a prose line that merely contains a pipe
    // directly above the table must not be taken for its header. A run with no
    // delimiter is a cut between the header and it, where the last pipe line is
    // the only line that can be the header. A blank line after the last row
    // CLOSES the table: the tail then starts a construct of its own (a separate
    // table must not inherit this one's header, #1096).
    let body = prefix.strip_suffix('\n').unwrap_or(prefix);
    if body.contains('\n')
        && body
            .rsplit('\n')
            .next()
            .is_some_and(|line| line.trim().is_empty())
    {
        return None;
    }
    let last = lines.iter().rposition(|line| !line.trim().is_empty())?;
    // A prefix that does not end at a line boundary was cut MID-LINE: its last
    // line is a fragment the tail completes (#570).
    let cut_mid_line = !prefix.ends_with('\n');
    if !lines[last].contains('|') {
        return None;
    }
    let header = table_header_index(&lines, last)?;
    let delimiter = lines
        .get(header + 1)
        .filter(|line| is_delimiter_row(line))
        .copied();
    // Only the header or the delimiter row itself can be the cut line; after a
    // body row the tail starts on a new line instead.
    let joins = cut_mid_line && (header == last || (delimiter.is_some() && header + 1 == last));
    Some(OpenConstruct::Table {
        header: lines[header],
        delimiter,
        joins,
    })
}

/// The line index of the table header whose last row is `last`, when the run
/// of pipe lines ending there has a header shape: a delimiter row in the run
/// names the header as the line above it (so a prose line containing a pipe
/// just above the table is not mistaken for it); with no delimiter the cut sits
/// between the header and it, and the last pipe line is the header.
fn table_header_index(lines: &[&str], last: usize) -> Option<usize> {
    let mut start = last;
    while start > 0 && lines[start - 1].trim().contains('|') {
        start -= 1;
    }
    match (start..=last).find(|&index| is_delimiter_row(lines[index])) {
        // The delimiter is the table's second line, so the header is above it;
        // a run that begins with a delimiter has no header in this prefix.
        Some(delimiter) if delimiter > start => Some(delimiter - 1),
        Some(_) => None,
        None => Some(last),
    }
}

/// The markdown lead a projection's cut tail needs before its own text so the
/// cut renders intact (spec #561, ticket #563): a fence opener matching the
/// one the delivered prefix left unclosed, or the header/delimiter rows a
/// table's remaining body rows need to parse as the table they continue. A cut
/// inside a header or delimiter row ends the lead at the cut, so the tail's
/// first line completes that row instead of starting a new one (#570).
/// `None` when the prefix ends in a neutral state — or when the tail no
/// longer carries the construct's content (a plain line after a table ends
/// it), where a lead would only invent markdown.
pub(crate) fn neutralize_tail(prefix: &str, suffix: &str) -> Option<String> {
    let construct = match open_construct(prefix) {
        // A fence's lines are code: never reinterpret them as table rows.
        Some(fence @ OpenConstruct::Fence { .. }) => Some(fence),
        // A cut MID-LINE whose prefix-only view names the last line the
        // header: only the tail's completion can tell that fragment from the
        // delimiter row it may really be (#570). Every other shape already has
        // a sound prefix-only answer, and the completed view must not shadow it
        // (a body row cut before a delimiter-shaped line is not a new table).
        Some(
            table @ OpenConstruct::Table {
                delimiter: None,
                joins: true,
                ..
            },
        ) => partial_table(prefix, suffix).or(Some(table)),
        // A fragment the prefix alone does not even see as a table (its last
        // line carries no pipe yet) is still completed by the tail.
        None => partial_table(prefix, suffix),
        // Any other open construct is already a sound prefix-only answer.
        Some(table) => Some(table),
    };
    construct?.lead(suffix)
}

impl OpenConstruct<'_> {
    /// The lead a cut tail needs before its own text so the construct renders
    /// intact, or `None` when the tail no longer carries its content (a plain
    /// line after a table ends it), where a lead would only invent markdown.
    fn lead(&self, suffix: &str) -> Option<String> {
        match self {
            Self::Fence { ticks } => Some(format!("{}\n", "`".repeat(*ticks))),
            Self::Table {
                header,
                delimiter,
                joins,
            } => {
                if !tail_continues_table(suffix, *joins) {
                    return None;
                }
                let mut lead = String::from(*header);
                if let Some(delimiter) = delimiter {
                    lead.push('\n');
                    lead.push_str(delimiter);
                }
                // A cut MID-LINE (`joins`) is completed by the tail's own first
                // line, so the lead must stop at the cut; any other cut starts
                // the tail on a fresh line.
                if !joins {
                    lead.push('\n');
                }
                Some(lead)
            }
        }
    }
}

/// The table a MID-LINE cut leaves open, read from the prefix and the tail
/// together: the prefix's last line is a fragment whose first pipe (or first
/// dash) may still be in the tail, so [`open_construct`] alone cannot tell a
/// header from the delimiter row it is. The tail's first line completes it, and
/// only a completion that actually reads as the table's delimiter or header row
/// counts — a setext heading's `---` after a prose line stays prose (#570).
fn partial_table<'a>(prefix: &'a str, suffix: &str) -> Option<OpenConstruct<'a>> {
    if prefix.ends_with('\n') {
        return None;
    }
    let lines: Vec<&'a str> = prefix.split('\n').collect();
    let last = lines.len().checked_sub(1)?;
    let mut rest = suffix.lines();
    let completed = format!("{}{}", lines[last], rest.next().unwrap_or_default());
    if is_delimiter_row(&completed) {
        let header = lines.get(last.checked_sub(1)?)?;
        // The line above a delimiter row is the table's header.
        if !header.contains('|') || is_delimiter_row(header) {
            return None;
        }
        return Some(OpenConstruct::Table {
            header,
            delimiter: Some(lines[last]),
            joins: true,
        });
    }
    // A header row cut before its first pipe: the fragment plus the tail's
    // first line is the header, and the delimiter follows on the next line.
    if completed.contains('|') && rest.next().is_some_and(is_delimiter_row) {
        return Some(OpenConstruct::Table {
            header: lines[last],
            delimiter: None,
            joins: true,
        });
    }
    None
}

/// Whether the tail still carries the table's content. A plain line after the
/// table ends it, where a lead would only invent markdown; a MID-LINE cut
/// (`joins`) already continues the cut line, and a cut exactly on the line
/// break leaves its continuation on the tail's next line.
fn tail_continues_table(suffix: &str, joins: bool) -> bool {
    let mut lines = suffix.lines();
    let first = lines.next().unwrap_or_default();
    if joins {
        first.contains('|') || lines.next().is_some_and(|line| line.contains('|'))
    } else {
        first.contains('|')
    }
}

/// Fence every native table `text` carries that cannot fit one element (issue
/// #1098): the element chunker has no cleaner to fence such a table first, and a
/// cut inside it would repeat its header on the next element — counted as
/// another native table against the platform's per-card cap. A table that fits
/// is left alone (the chunker moves it whole); a table already inside a fence
/// is code already and is not wrapped twice.
fn fence_oversized_tables(text: &str, max: usize) -> Cow<'_, str> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<Cow<'_, str>> = Vec::with_capacity(lines.len());
    let mut changed = false;
    let mut fence: Option<usize> = None;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if let Some(open) = fence {
            if closes_fence(line, open) {
                fence = None;
            }
            out.push(Cow::Borrowed(line));
            i += 1;
            continue;
        }
        if let Some(open) = opens_fence(line) {
            fence = Some(open);
            out.push(Cow::Borrowed(line));
            i += 1;
            continue;
        }
        match table_end(&lines, i) {
            Some(end) => {
                let region = lines[i..end].join("\n");
                // The chunker's budget is in RAW characters, so a table whose
                // raw length outgrows it cannot be kept whole even when the
                // escaped measure fits (image rows shrink when escaped).
                if native_table_len(&region) > max || region.chars().count() > max {
                    out.push(Cow::Owned(fenced_table(&region)));
                    changed = true;
                } else {
                    out.extend(lines[i..end].iter().map(|line| Cow::Borrowed(*line)));
                }
                i = end;
            }
            None => {
                out.push(Cow::Borrowed(line));
                i += 1;
            }
        }
    }
    if changed {
        Cow::Owned(out.join("\n"))
    } else {
        Cow::Borrowed(text)
    }
}

/// A too-long table as one fenced block. The fence is the cap, not the length
/// of the table's longest backtick run: a run wider than the cap would choose a
/// fence the element splitter could no longer re-establish (#1309), while the
/// run itself is content. A table row never starts a line with backticks (it
/// starts with a pipe), so no row can close the block early, and every byte of
/// the table survives.
fn fenced_table(region: &str) -> String {
    let fence = "`".repeat(super::fenced_run(region).clamp(3, FENCE_RUN_CAP));
    format!("{fence}\n{region}\n{fence}")
}

/// The longest backtick run a fence may use: the cap [`clamp_fence_runs`]
/// enforces on fence syntax, and the reason the splitter never meets a fence it
/// cannot re-establish.
///
/// The lead and the closer the splitter adds are the SAME run
/// ([`neutralize_tail`]), so a fence needs its run twice in one element: a run
/// over about `max / 2` admits no content between them and no take fits. Before
/// this cap that unsatisfiable state had a degradation (cut the run as plain
/// text), and the degradation was the bug: the sanitizer decides code-vs-prose
/// in a pass over the WHOLE text, so taking the fence that decision relied on
/// away afterwards put raw `<` on the card (#1307). Real fences are at most a
/// handful of backticks, and the run of a fence is syntax; capping it before any
/// pass parses the text is what keeps the two passes from disagreeing.
///
/// [`CardMarkdown::clean`] and the splitter both clamp, because both are entry
/// points to a parse (the compaction fold body reaches the splitter with no
/// cleaner in front).
pub(crate) const FENCE_RUN_CAP: usize = 32;

/// The relation the cap must keep to the element budget: the fence's lead and
/// closer are the same run, so a run at the cap needs `2 * cap + 3` characters
/// of an element (the run twice, plus the newlines and one content character)
/// before it can carry content. A budget change that breaks this would make the
/// state the cap exists to prevent reachable again.
const _: () = assert!(
    2 * FENCE_RUN_CAP + 3 <= budget::CARD_ELEMENT.max,
    "a fence at the cap must re-open and close inside one element"
);

/// Truncate the run of every FENCE — an opener, and the run that closes one —
/// to [`FENCE_RUN_CAP`]: the content transform that keeps a fence
/// re-establishable on the next element, and with it the one parse owning
/// code-vs-prose (#1305, #1309).
///
/// Only syntax is touched, and the walk decides what is syntax exactly as
/// [`CardMarkdown::clean`] does, so the clamp cannot turn code into prose: a
/// wide run inside an open fence is code content unless it closes the block, a
/// run that does not start its line is inline content, and four or more leading
/// spaces is an indented code block — all keep every tick. Indentation on a
/// clamped line is kept as authored; a list item's run reaches column 0 through
/// [`hoist_list_blocks`] first, which is why the caller clamps after hoisting.
///
/// A clamped opener is rendered as a CLOSED empty code block: its own closer
/// follows immediately. Leaving it open would turn the rest of the text into
/// code — the sanitizer would then leave its `<` unescaped, the gap this
/// transform exists to close — and a later wide run would simply become the
/// next opener, so the swallow would move rather than end (#1309). The element
/// shows an empty block (the accepted degradation of a degenerate run, #1305)
/// and everything after it is prose again.
///
/// Idempotent: a clamped opener arrives already closed and every run is inside
/// the cap, so a second pass allocates nothing.
fn clamp_fence_runs(text: &str) -> Cow<'_, str> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<Cow<'_, str>> = Vec::with_capacity(lines.len() + 1);
    let mut changed = false;
    // The open fence's run, tracked exactly as `clean` tracks it, so "syntax"
    // here is what the cleaner will call syntax.
    let mut fence: Option<usize> = None;
    for line in lines {
        let indent = leading_spaces(line);
        let run = line[indent..].chars().take_while(|c| *c == '`').count();
        let clamped = || {
            Cow::Owned(format!(
                "{}{}{}",
                " ".repeat(indent),
                "`".repeat(FENCE_RUN_CAP),
                &line[indent + run..]
            ))
        };
        match fence {
            Some(open) => {
                if closes_fence(line, open) {
                    fence = None;
                    if run > FENCE_RUN_CAP {
                        changed = true;
                        out.push(clamped());
                    } else {
                        out.push(Cow::Borrowed(line));
                    }
                } else {
                    // Code content: every tick is data.
                    out.push(Cow::Borrowed(line));
                }
            }
            None => match opens_fence(line) {
                Some(_) => {
                    if run > FENCE_RUN_CAP {
                        changed = true;
                        out.push(clamped());
                        out.push(Cow::Owned("`".repeat(FENCE_RUN_CAP)));
                    } else {
                        fence = Some(run);
                        out.push(Cow::Borrowed(line));
                    }
                }
                None => out.push(Cow::Borrowed(line)),
            },
        }
    }
    if changed {
        Cow::Owned(out.join("\n"))
    } else {
        Cow::Borrowed(text)
    }
}

/// The construct-aware markdown split behind [`super::clip::Clip::split`]
/// (reach it there, never directly): split `text` into chunks of at most `max`
/// characters for separate card elements (issue #1096), each
/// **self-contained** as markdown: a chunk that
/// starts inside a construct the previous chunk left open re-establishes it
/// with the lead [`neutralize_tail`] gives a cut tail, and a chunk that ends
/// inside a fenced block closes it. The platform parses every element on its
/// own, so a bare continuation would render the code it carries as prose and
/// turn the original closer into a new opener, swallowing what follows.
///
/// A table that fits is moved whole to the next element instead of being cut —
/// a repeated header is a second table, and the platform caps tables per card —
/// and one too long for an element is fenced whole by
/// [`fence_oversized_tables`], so no chunk starts inside a table and its header
/// is never repeated. The lead machinery still handles a fence.
///
/// Cuts prefer line boundaries (so an opener or closer is never split
/// mid-token); a line longer than the budget falls back to a character cut.
///
/// Every fence run is clamped to [`FENCE_RUN_CAP`] FIRST (see there), so a
/// fence always fits one element twice: the shrink below only pays for the
/// closer of an ordinary take, and never has to choose a degradation for a
/// fence it cannot re-establish. The added lines are markdown, not content:
/// callers that account for the text's own characters must use the timeline's
/// `lead` mechanism instead.
pub(super) fn split_construct_aware(text: &str, max: usize) -> Vec<String> {
    let max = max.max(1);
    let clamped = clamp_fence_runs(text);
    let text = fence_oversized_tables(&clamped, max);
    let mut chunks = Vec::new();
    // The ORIGINAL text delivered so far (never the added markers): the
    // prefix whose open construct the next chunk must re-establish.
    let mut consumed = String::new();
    let mut rest = text.as_ref();
    while !rest.is_empty() {
        let lead = neutralize_tail(&consumed, rest).unwrap_or_default();
        let mut budget = max.saturating_sub(lead.chars().count()).max(1);
        let mut raw = take_line_bounded(rest, budget);
        // Keep a native table whole on one element: a cut inside one repeats
        // its header as a SECOND table, and the platform caps tables per card.
        // When the table started inside this take, end the chunk before it and
        // let the next take carry it whole (a table too long for one element
        // was already fenced by [`fence_oversized_tables`]).
        if !matches!(open_construct(&consumed), Some(OpenConstruct::Table { .. }))
            && matches!(
                open_construct(&format!("{consumed}{raw}")),
                Some(OpenConstruct::Table { .. })
            )
            && let Some(offset) = open_table_start(raw)
            && offset > 0
        {
            raw = &raw[..offset];
        }
        // A fence still open at the cut costs a newline plus the opener's own
        // run; shrink the take until the chunk plus its closer fits. Every run
        // is clamped before this point, so the closer always fits an element;
        // only the take has to shrink.
        let mut ticks = open_fence_ticks(&format!("{consumed}{raw}"));
        while let Some(open) = ticks {
            debug_assert!(
                open <= FENCE_RUN_CAP,
                "the splitter met an unclamped fence run: {open} ticks"
            );
            let total = lead.chars().count() + raw.chars().count() + open + 1;
            if total <= max {
                break;
            }
            // Shrinking the take by `d` also shortens the run that sizes the
            // closer by at most `d`, so at most half the deficit can survive
            // the cut; stepping by the whole deficit assumed an `open` that
            // never shrinks and jumped past the fit.
            let shrink = (total - max).div_ceil(2).max(1);
            // The take, not the budget, is what the deficit is measured
            // against: a budget past the take's own length changes nothing, so
            // subtracting from it spins until it drops below the take (a
            // 1.5k-tick line spent 1.5k iterations here).
            let taken = raw.chars().count();
            let next = taken.saturating_sub(shrink).max(1);
            if next >= taken {
                break;
            }
            budget = next;
            raw = take_line_bounded(rest, budget);
            ticks = open_fence_ticks(&format!("{consumed}{raw}"));
        }
        let mut chunk = String::with_capacity(lead.len() + raw.len() + 8);
        chunk.push_str(&lead);
        chunk.push_str(raw);
        if let Some(ticks) = ticks {
            if !chunk.ends_with('\n') {
                chunk.push('\n');
            }
            chunk.push_str(&"`".repeat(ticks));
        }
        chunks.push(chunk);
        consumed.push_str(raw);
        rest = &rest[raw.len()..];
    }
    chunks
}

/// The tick count of the fence `prefix` leaves open, if it leaves one.
fn open_fence_ticks(prefix: &str) -> Option<usize> {
    match open_construct(prefix)? {
        OpenConstruct::Fence { ticks } => Some(ticks),
        OpenConstruct::Table { .. } => None,
    }
}

/// The byte offset at which the table `prefix` ends inside starts (its header
/// line), when the prefix's last non-blank line is a row of one. Mirrors
/// [`open_construct`]'s shape test.
fn open_table_start(prefix: &str) -> Option<usize> {
    let lines: Vec<&str> = prefix.split('\n').collect();
    let last = lines.iter().rposition(|line| !line.trim().is_empty())?;
    if !lines[last].contains('|') {
        return None;
    }
    let header = table_header_index(&lines, last)?;
    Some(lines[..header].iter().map(|line| line.len() + 1).sum())
}

/// The characters a native table costs its element once every row is escaped
/// (a row's `<` expands), newlines included: the element chunker measures the
/// escaped text, so a table that fits before escaping may not fit after.
fn native_table_len(region: &str) -> usize {
    region
        .split('\n')
        .map(|line| escape_line(line).chars().count() + 1)
        .sum()
}

/// The longest prefix of `text` within `max` chars ending at a line boundary,
/// falling back to the character cut when the line itself is longer than the
/// budget (or the text carries no newline).
pub(crate) fn take_line_bounded(text: &str, max: usize) -> &str {
    let max = max.max(1);
    // The whole text fits: take it all, newlines and all.
    let Some((end, _)) = text.char_indices().nth(max) else {
        return text;
    };
    let head = &text[..end];
    match head.rfind('\n') {
        Some(pos) => &text[..=pos],
        None => head,
    }
}

/// The number of leading ASCII spaces in `line`.
fn leading_spaces(line: &str) -> usize {
    line.bytes().take_while(|b| *b == b' ').count()
}

/// The content column of a list item marker on `line`, if any: the column just
/// after `1.`/`1)`/`-`/`*`/`+` and its following spaces (one or more). Any
/// indentation is accepted because a nested item is indented past its parent.
fn list_content_indent(line: &str) -> Option<usize> {
    let indent = leading_spaces(line);
    let rest = &line[indent..];
    let marker = if rest.starts_with('-') || rest.starts_with('*') || rest.starts_with('+') {
        1
    } else {
        let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits == 0 {
            return None;
        }
        match rest.as_bytes().get(digits) {
            Some(b'.' | b')') => digits + 1,
            _ => return None,
        }
    };
    let after = &rest[marker..];
    let spaces = leading_spaces(after);
    if spaces == 0 {
        return None;
    }
    Some(indent + marker + spaces)
}

/// A fenced-block opener: its leading-space count and backtick run. Mirrors
/// [`opens_fence`] but accepts any indentation — a list item's content indent
/// can be deeper than CommonMark's three-space fence rule.
fn fence_opener(line: &str) -> Option<(usize, usize)> {
    let indent = leading_spaces(line);
    let rest = &line[indent..];
    let run = rest.bytes().take_while(|b| *b == b'`').count();
    if run < 3 || rest[run..].contains('`') {
        return None;
    }
    Some((indent, run))
}

/// Whether `line` starts a blockquote once its indentation is ignored.
fn is_quote(line: &str) -> bool {
    line.trim_start_matches(' ').starts_with('>')
}

/// Hoist fenced blocks and blockquotes that a list item indents out of the
/// list, to column 0 (#1293). Feishu's card markdown requires a fence and a
/// `>` to start at the beginning of the line; nested under a list item they
/// are silently dropped from the delivered card. The item's marker stays, so
/// the step keeps its number (the platform honours the literal `2.`/`3.`
/// after the interruption; measured 2026-12-07).
///
/// Code content keeps its indentation RELATIVE to the fence opener. A trailing
/// line that belonged to the same item is dedented too, so prose cannot turn
/// into an indented code block. A column-0 fence is copied verbatim, body
/// included, so its lines are never read as list structure.
///
/// A 1-3-space indented construct is hoisted even when the chunk carries no
/// list marker: `clean` also runs per element, and a split can put the item's
/// marker on the previous element while its fence lands here. The platform
/// drops either indentation, so the visible marker is not the trigger — the
/// platform rule is.
fn hoist_list_blocks(text: &str) -> Cow<'_, str> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<Cow<'_, str>> = Vec::with_capacity(lines.len());
    // The current list item's content column; `None` outside a list.
    let mut item: Option<usize> = None;
    // Whether lines after a hoisted construct still belong to that item and
    // must be dedented to column 0.
    let mut dedent_rest = false;
    let mut changed = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let indent = leading_spaces(line);
        // The line sits in the current item's own block: at least at its
        // content column, and no more than three spaces past it. Four or more
        // spaces past it is an indented code block, and a marker there is code.
        let in_item = item.is_some_and(|content| indent >= content && indent <= content + 3);

        if let Some(content) = list_content_indent(line) {
            // A marker indented four or more spaces is a top-level indented
            // code block, not a list item — unless it sits in an enclosing
            // item's block (a nested list). Reading the code sample as a list
            // would let the fence inside it be hoisted as live markdown.
            if indent < 4 || in_item {
                item = Some(content);
                dedent_rest = false;
                out.push(Cow::Borrowed(line));
                i += 1;
                continue;
            }
        }

        if line.trim().is_empty() {
            out.push(Cow::Borrowed(line));
            i += 1;
            continue;
        }

        if let Some((base, run)) = fence_opener(line) {
            if base == 0 {
                // Already at column 0: copy it and its body verbatim so code
                // lines cannot be read as list structure. A column-0 fence ends
                // the list; a following indented line is outside the item and
                // stays as authored (the control case is byte-identical).
                item = None;
                dedent_rest = false;
                let start = i;
                i += 1;
                while i < lines.len() && !closes_fence(lines[i], run) {
                    i += 1;
                }
                if i < lines.len() {
                    i += 1; // the closer
                }
                out.extend(lines[start..i].iter().map(|l| Cow::Borrowed(*l)));
                continue;
            }
            if base <= 3 || in_item {
                out.push(Cow::Owned(line[base..].to_string()));
                changed = true;
                i += 1;
                while i < lines.len() {
                    let body = lines[i];
                    let raw_cut = leading_spaces(body);
                    let content_cut = raw_cut.min(base);
                    if closes_fence(&body[content_cut..], run) {
                        // The platform wants the closer at the line's start
                        // too; an indented one would leave the fence open.
                        out.push(Cow::Owned(body[raw_cut..].to_string()));
                        i += 1;
                        break;
                    }
                    out.push(Cow::Owned(body[content_cut..].to_string()));
                    i += 1;
                }
                dedent_rest = item.is_some();
                continue;
            }
        }

        if indent > 0 && (indent <= 3 || in_item) && is_quote(line) {
            // Consume the quote block only through the item's own block: a
            // continuation four or more spaces past its content column is an
            // indented code block, and must not be delivered as live `>`.
            let quote_max = item.map_or(3, |content| content + 3);
            while i < lines.len() {
                let body = lines[i];
                if !is_quote(body) || leading_spaces(body) > quote_max {
                    break;
                }
                let cut = leading_spaces(body);
                out.push(Cow::Owned(body[cut..].to_string()));
                i += 1;
            }
            changed = true;
            dedent_rest = item.is_some();
            continue;
        }

        if dedent_rest {
            if let Some(content) = item
                && indent >= content
            {
                out.push(Cow::Owned(line[content..].to_string()));
                changed = true;
                i += 1;
                continue;
            }
            dedent_rest = false;
        }

        if item.is_some_and(|content| indent < content) {
            item = None;
        }
        out.push(Cow::Borrowed(line));
        i += 1;
    }
    if !changed {
        return Cow::Borrowed(text);
    }
    Cow::Owned(
        out.iter()
            .map(|line| line.as_ref())
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// Per-card markdown hygiene state.
pub(crate) struct CardMarkdown {
    /// Tables this card may still render natively; later ones become code.
    tables_left: usize,
    /// The content-rejection fallback: every element is fenced as code, the
    /// one form the platform's card parser accepts unconditionally.
    fenced: bool,
}

impl CardMarkdown {
    pub(crate) fn new() -> Self {
        Self {
            tables_left: MAX_CARD_TABLES,
            fenced: false,
        }
    }

    /// [`Self::new`] for a card whose content Feishu already rejected once:
    /// the caller fences every element instead of cleaning it.
    pub(crate) fn fenced() -> Self {
        Self {
            tables_left: 0,
            fenced: true,
        }
    }

    /// Whether the whole-card fallback is active.
    pub(crate) fn is_fenced(&self) -> bool {
        self.fenced
    }

    /// The content of one markdown element under this card's policy: cleaned
    /// normally, or fenced verbatim when the fallback is active. Callers that
    /// chunk one blob across several elements (text) chunk first and fence
    /// per chunk, so no element holds an unclosed fence.
    pub(crate) fn element(&mut self, text: &str) -> String {
        if self.fenced {
            fenced_code(text, None)
        } else {
            self.clean(text)
        }
    }

    /// Sanitize one markdown blob for the card, consuming table budget.
    pub(crate) fn clean(&mut self, text: &str) -> String {
        // One parse owns code-vs-prose: the hoist can turn an indented run into
        // a fence opener, so clamp AFTER it and before any line is classified.
        // The split that runs later then never takes away a construct this pass
        // relied on — the sanitizer gap of #1307 (`FENCE_RUN_CAP`).
        let hoisted = hoist_list_blocks(text);
        let text = clamp_fence_runs(&hoisted);
        let lines: Vec<&str> = text.split('\n').collect();
        let mut out: Vec<String> = Vec::with_capacity(lines.len());
        let mut i = 0;
        // `Some(n)` while inside a fenced code block opened by `n` backticks:
        // its lines pass through verbatim (Feishu renders them literally, so
        // escaping inside would show the escape itself).
        let mut fence: Option<usize> = None;
        // The previous line ended with an inline link's `](`, leaving this line
        // to carry the destination (see [`escape_line_with`]).
        let mut destination_open = false;
        // Link-label `[` openers the previous lines left unmatched, so a label
        // split across a line break still recognises its `](`.
        let mut label_carry = 0usize;
        while i < lines.len() {
            let line = lines[i];
            if let Some(open) = fence {
                out.push(line.to_string());
                if closes_fence(line, open) {
                    fence = None;
                }
                destination_open = false;
                label_carry = 0;
                i += 1;
                continue;
            }
            if let Some(open) = opens_fence(line) {
                fence = Some(open);
                out.push(line.to_string());
                destination_open = false;
                label_carry = 0;
                i += 1;
                continue;
            }
            if let Some(end) = table_end(&lines, i) {
                let region = lines[i..end].join("\n");
                if self.tables_left == 0
                    || end - i - 2 > MAX_TABLE_ROWS
                    // A table that outgrows one element is code here too, like
                    // an over-budget one: the card must not count it as a native
                    // table and then split it across elements, where a repeated
                    // header is another table against the per-card cap (#1096).
                    // The chunker fences such a table itself for raw callers
                    // (#1098); this keeps the cleaner's own budget in step.
                    || native_table_len(&region) > budget::CARD_ELEMENT.max
                {
                    out.push(fenced_table(&region));
                } else {
                    self.tables_left -= 1;
                    out.extend(lines[i..end].iter().map(|l| escape_line(l)));
                }
                destination_open = false;
                label_carry = 0;
                i = end;
                continue;
            }
            if line.trim().is_empty() {
                // Inline parsing does not cross a blank line.
                destination_open = false;
                label_carry = 0;
            }
            out.push(escape_line_with(line, destination_open, label_carry));
            destination_open = opens_link_destination(line, label_carry);
            label_carry = label_depth(label_carry, line);
            i += 1;
        }
        out.join("\n")
    }
}

/// The end (exclusive) of the markdown table starting at `start`, if any: a
/// row containing a pipe, a delimiter row, then the body rows (non-blank
/// lines that still carry a pipe). Mirrors what the platform counts as one
/// table closely enough to budget defensively.
fn table_end(lines: &[&str], start: usize) -> Option<usize> {
    let header = lines.get(start)?;
    if !header.contains('|') {
        return None;
    }
    if !is_delimiter_row(lines.get(start + 1)?) {
        return None;
    }
    let mut end = start + 2;
    while let Some(line) = lines.get(end) {
        if line.trim().is_empty() || !line.contains('|') {
            break;
        }
        end += 1;
    }
    Some(end)
}

/// A GFM delimiter row: only `-`, `:`, `|` and spaces, with at least one `-`.
fn is_delimiter_row(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty()
        && trimmed.contains('|')
        && trimmed.contains('-')
        && trimmed.chars().all(|c| matches!(c, '-' | ':' | '|' | ' ' | '\t'))
}

/// A line that opens a fenced code block: up to three leading spaces, a run
/// of three or more backticks, and no backtick in the info string. Returns
/// the run length (a closing fence must be at least as long). Shared with the
/// forward transcript, which hoists a row's fence to column 0 (ADR-0131 §4.3).
pub(crate) fn opens_fence(line: &str) -> Option<usize> {
    let (indent, run) = fence_opener(line)?;
    (indent <= 3).then_some(run)
}

/// A line that closes a fence opened with `open` backticks: at most three
/// leading spaces, a run of at least `open` backticks, then only whitespace
/// (CommonMark). A four-space-indented run inside a fence is code content, not
/// a closer.
pub(crate) fn closes_fence(line: &str, open: usize) -> bool {
    let indent = leading_spaces(line);
    if indent > 3 {
        return false;
    }
    let rest = &line[indent..];
    let run = rest.bytes().take_while(|b| *b == b'`').count();
    run >= open && rest[run..].trim().is_empty()
}

/// Escape `<` and downgrade images in one line, leaving inline code spans
/// verbatim. The caller guarantees the line is outside a fenced code block.
///
/// A code span's content is literal text in CommonMark — the renderer does not
/// decode entities there, so an injected `&#60;` would be shown as the escape
/// itself (#519). The span is therefore passed through exactly as authored,
/// images included.
fn escape_line(line: &str) -> String {
    escape_line_with(line, false, 0)
}

/// [`escape_line`] with the caller's knowledge of the constructs a line break
/// hides: `destination_open` says the PREVIOUS line ended with an inline link's
/// `](` and no destination yet, so a `<uri>` opening this line is that link's
/// destination (CommonMark allows one line ending in the gap) and keeps the
/// escape; `label_carry` is the previous line's unmatched link-label `[` count,
/// so a label that spans the break still recognises its `](`.
fn escape_line_with(line: &str, destination_open: bool, label_carry: usize) -> String {
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < line.len() {
        let c = line[i..].chars().next().expect("index on a char boundary");
        if c == '`' {
            if escaped_by_backslash(line, i) {
                // The escape consumes `\` + this single backtick (the
                // backslash itself was already emitted as text); any remaining
                // backticks still form a delimiter candidate.
                out.push(c);
                i += 1;
                continue;
            }
            match code_span(line, i) {
                Some((end, span)) => {
                    out.push_str(span);
                    i = end;
                }
                // A backtick string that finds no match is literal text as a
                // whole: advance past the ENTIRE run, never retry from its
                // suffix, or the suffix could pair with a later run and
                // smuggle the run's raw `<` through as span content.
                None => {
                    let run = line[i..].chars().take_while(|c| *c == '`').count();
                    out.push_str(&line[i..i + run]);
                    i += run;
                }
            }
            continue;
        }
        if c == '<' {
            let (expanded, end) = if escaped_by_backslash(line, i) {
                // `\<…>` is literal text, not an autolink: escape it like any
                // other `<` so the backslash keeps escaping the bracket.
                (Cow::Borrowed(LESS_THAN_ESCAPE), i + 1)
            } else if (destination_open && line[..i].trim_matches([' ', '\t']).is_empty())
                || is_link_destination(line, i, label_carry)
            {
                // An authored pointy link destination: normalize it to the
                // plain form Feishu parses (#1235), or keep the escape when it
                // does not close on this line.
                match pointy_destination(line, i) {
                    Some((end, destination)) => (Cow::Owned(destination), end),
                    None => (Cow::Borrowed(LESS_THAN_ESCAPE), i + 1),
                }
            } else {
                angle_expansion(line, i)
            };
            out.push_str(&expanded);
            i = end;
            continue;
        } else if c == '!' && line[i..].starts_with("![") {
            match image_span(line, i) {
                Some((end, link)) => {
                    out.push_str(&link);
                    i = end;
                    continue;
                }
                None => out.push(c),
            }
        } else {
            out.push(c);
        }
        i += c.len_utf8();
    }
    out
}

/// Whether the character at `at` is escaped by an immediately preceding run
/// of an odd number of backslashes. The reference CommonMark parser consumes
/// `\` + the escaped character before backtick handling, so an escaped
/// backtick is never a delimiter (an even run leaves it one). Backslashes
/// INSIDE a span are literal and do not shield its closer — that is
/// [`code_span`]'s business, not this check's.
fn escaped_by_backslash(line: &str, at: usize) -> bool {
    line[..at].chars().rev().take_while(|c| *c == '\\').count() % 2 == 1
}

/// The inline code span starting at `start` (a backtick), if it closes on this
/// line: the byte offset just past the closing run and the span text
/// (delimiters included), verbatim.
///
/// CommonMark pairing: a maximal run of `n` backticks closes at the next run
/// of exactly `n` backticks; runs of other lengths inside the span are
/// content, and a backslash before the closer does not shield it. `None` means
/// the run is literal text — an unclosed opener, or a run that can only close
/// a span opened elsewhere. The caller consumes a failed run whole, and a span
/// crossing a line break is never trusted (both runs stay unmatched per line),
/// so unsupported shapes are escaped conservatively instead of trusted.
fn code_span(line: &str, start: usize) -> Option<(usize, &str)> {
    let open = line[start..].chars().take_while(|c| *c == '`').count();
    let mut i = start + open;
    while i < line.len() {
        if line.as_bytes()[i] == b'`' {
            let run = line[i..].chars().take_while(|c| *c == '`').count();
            if run == open {
                let end = i + run;
                return Some((end, &line[start..end]));
            }
            i += run;
            continue;
        }
        let c = line[i..].chars().next().expect("index on a char boundary");
        i += c.len_utf8();
    }
    None
}

/// Rewrite the CommonMark autolink starting at `start` (the `<`) into an
/// explicit link — `<https://example.com/x>` becomes
/// `[https://example.com/x](https://example.com/x)` (#1175) — so the `<` escape
/// cannot leave the brackets visible with a `>` for Feishu's bare-URL
/// detection to swallow. Returns the byte offset just past the
/// closing `>` and the rewritten text, or `None` when the span is not an
/// autolink — a Feishu tag, or a URI that would not survive the rewrite — so
/// the caller falls back to the `<` escape.
fn autolink_span(text: &str, start: usize) -> Option<(usize, String)> {
    let close = start + 1 + text[start + 1..].find('>')?;
    let uri = &text[start + 1..close];
    if !is_autolink_uri(uri) {
        return None;
    }
    Some((close + 1, explicit_link(uri)))
}

/// `<uri>`'s replacement as an explicit link that survives anything CommonMark's
/// autolink rule admits (every character but control, space, `<` and `>`). The
/// label shows the URI unchanged, so a markdown-significant character becomes
/// its numeric entity — `|` included, which would otherwise split a table cell
/// (the platform decodes the entity back as text, as the ledger's labels
/// already rely on). The destination keeps the authored target wherever the URI
/// grammar allows it (see [`push_destination`]).
fn explicit_link(uri: &str) -> String {
    let mut link = String::with_capacity(uri.len() * 2 + 5);
    link.push('[');
    for c in uri.chars() {
        match c {
            '&' => link.push_str(AMPERSAND_ESCAPE),
            '[' => link.push_str("&#91;"),
            ']' => link.push_str("&#93;"),
            '\\' => link.push_str("&#92;"),
            '`' => link.push_str("&#96;"),
            '|' => link.push_str("&#124;"),
            '*' => link.push_str(ASTERISK_ESCAPE),
            '_' => link.push_str(UNDERSCORE_ESCAPE),
            '~' => link.push_str("&#126;"),
            _ => link.push(c),
        }
    }
    link.push_str("](");
    push_destination(&mut link, uri);
    link.push(')');
    link
}

/// Escape agent-controlled text so card Markdown displays every character
/// literally and can never form a link, code span, emphasis or tag.
pub(crate) fn markdown_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str(AMPERSAND_ESCAPE),
            '[' => out.push_str("&#91;"),
            ']' => out.push_str("&#93;"),
            '\\' => out.push_str("&#92;"),
            '`' => out.push_str("&#96;"),
            '|' => out.push_str("&#124;"),
            '*' => out.push_str(ASTERISK_ESCAPE),
            '_' => out.push_str(UNDERSCORE_ESCAPE),
            '~' => out.push_str("&#126;"),
            '<' => out.push_str("&#60;"),
            '>' => out.push_str("&#62;"),
            '(' => out.push_str("&#40;"),
            ')' => out.push_str("&#41;"),
            '\n' => out.push('\n'),
            c if c.is_control() => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

/// Render one line of agent-controlled text as an inline code span whose
/// backtick delimiter is longer than any backtick run in the line. Inside a
/// code span Markdown is literal and GFM does not autolink a bare `https://`
/// or `www.` target, so a consent card can show the full text without making it
/// clickable before explicit consent. Empty lines stay empty so callers keep
/// their line breaks.
pub(crate) fn inline_code_literal(line: &str) -> String {
    if line.is_empty() {
        return String::new();
    }
    let clean: String = line
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut longest = 0usize;
    let mut run = 0usize;
    for c in clean.chars() {
        if c == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    let delimiter = "`".repeat(longest + 1);
    let all_spaces = clean.chars().all(|c| c == ' ');
    let pad = clean.starts_with('`')
        || clean.ends_with('`')
        || (clean.starts_with(' ') && clean.ends_with(' ') && !all_spaces);
    if pad {
        format!("{delimiter} {clean} {delimiter}")
    } else {
        format!("{delimiter}{clean}{delimiter}")
    }
}

/// One safe explicit markdown link: the visible `label` is [`markdown_literal`]
/// escaped and the destination goes through [`push_link_destination`]. Used
/// where a URL comes from an agent and must stay a single link whose decoded
/// destination is the exact authored target.
pub(crate) fn markdown_link(label: &str, destination: &str) -> String {
    let mut link = String::with_capacity(label.len() + destination.len() + 8);
    link.push('[');
    link.push_str(&markdown_literal(label));
    link.push_str("](");
    push_link_destination(&mut link, destination);
    link.push(')');
    link
}

/// Append an agent-supplied destination so the parser decodes it back to the
/// exact URI: Markdown structural punctuation is backslash-escaped (CommonMark
/// unescapes ASCII punctuation inside a destination), other URI characters are
/// emitted verbatim — including reserved parentheses, brackets and query
/// punctuation, since percent-encoding them can identify another resource —
/// and only characters a URI cannot carry become percent-encoded octets.
fn push_link_destination(out: &mut String, uri: &str) {
    for c in uri.chars() {
        if matches!(c, '[' | ']' | '(' | ')' | '\\' | '`' | '|') {
            out.push('\\');
            out.push(c);
        } else if is_destination_char(c) {
            out.push(c);
        } else {
            push_percent_encoded(out, c);
        }
    }
}

/// Append `uri` as a markdown link destination that resolves to the authored
/// target: a character the URI grammar carries is emitted verbatim, a
/// parenthesis in an unbalanced destination is backslash-escaped (CommonMark's
/// own destination escape, which the renderer unescapes to the same target),
/// and any other character — whitespace included — becomes its percent-encoded
/// octets.
fn push_destination(out: &mut String, uri: &str) {
    let balanced = balanced_parens(uri);
    for c in uri.chars() {
        if matches!(c, '(' | ')') && !balanced {
            out.push('\\');
            out.push(c);
        } else if is_uri_char(c) {
            out.push(c);
        } else {
            push_percent_encoded(out, c);
        }
    }
}

/// The authored pointy link destination starting at `start` (a `<`) as the plain
/// destination Feishu's card markdown parses (#1235): the byte offset just past
/// the closing `>` and the replacement. The platform does not implement
/// CommonMark's angle-bracket form — it decodes the escaped `<` back and its
/// destination parser then produces a bogus target, so a tap tries an external
/// app. A backslash escapes only an ASCII punctuation character (§2.4); before
/// anything else it is literal destination content. `None` when no `>` closes
/// the destination on this line, where the caller keeps the `<` escape.
fn pointy_destination(text: &str, start: usize) -> Option<(usize, String)> {
    let mut raw = String::new();
    let mut i = start + 1;
    while i < text.len() {
        let c = text[i..].chars().next().expect("index on a char boundary");
        i += c.len_utf8();
        match c {
            '>' => {
                let mut destination = String::with_capacity(raw.len());
                push_destination(&mut destination, &raw);
                return Some((i, destination));
            }
            '\\' => {
                let escaped = text[i..].chars().next()?;
                i += escaped.len_utf8();
                // CommonMark strips the backslash only before ASCII
                // punctuation; `\q` is a literal backslash and `q`, so the
                // target keeps both rather than silently losing the former.
                if !escaped.is_ascii_punctuation() {
                    raw.push('\\');
                }
                raw.push(escaped);
            }
            _ => raw.push(c),
        }
    }
    None
}

/// Append `c` as the percent-encoded octets of its UTF-8 bytes: the canonical
/// spelling of a character no URI grammar carries unencoded.
fn push_percent_encoded(out: &mut String, c: char) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut buf = [0u8; 4];
    for byte in c.encode_utf8(&mut buf).bytes() {
        out.push('%');
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
}

/// Whether every `)` in `uri` has a preceding `(` to pair with.
fn balanced_parens(uri: &str) -> bool {
    let mut depth = 0usize;
    for c in uri.chars() {
        match c {
            '(' => depth += 1,
            ')' => match depth.checked_sub(1) {
                Some(next) => depth = next,
                None => return false,
            },
            _ => {}
        }
    }
    depth == 0
}

/// The link-label `[` openers `line` leaves unmatched, starting from `carry`
/// (the previous line's count, so a label may span the line break CommonMark
/// allows). An escaped bracket does not count, and a `]` with nothing to close
/// is literal text. An inline code span and an autolink are not label syntax:
/// their brackets are content, so both are skipped whole.
fn label_depth(carry: usize, line: &str) -> usize {
    let mut depth = carry;
    let mut i = 0;
    while i < line.len() {
        let c = line[i..].chars().next().expect("index on a char boundary");
        if c == '`' && !escaped_by_backslash(line, i) {
            match code_span(line, i) {
                Some((end, _)) => {
                    i = end;
                    continue;
                }
                None => {
                    let run = line[i..].chars().take_while(|c| *c == '`').count();
                    i += run;
                    continue;
                }
            }
        }
        if c == '<'
            && !escaped_by_backslash(line, i)
            && let Some((end, _)) = autolink_span(line, i)
        {
            i = end;
            continue;
        }
        if !escaped_by_backslash(line, i) {
            match c {
                '[' => depth += 1,
                ']' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        i += c.len_utf8();
    }
    depth
}

/// Whether `line` leaves an inline link's destination gap open — it ends with a
/// link label's `](` — so a `<uri>` opening the NEXT line is that link's
/// destination. The `]` needs its `[` opener: `literal](` is prose.
fn opens_link_destination(line: &str, label_carry: usize) -> bool {
    let line = line.trim_end_matches([' ', '\t']);
    let inline = line
        .strip_suffix("](")
        .is_some_and(|label| label_depth(label_carry, label) > 0);
    // A reference definition's destination may open the next line too, and its
    // label may itself span lines (`[foo` / `bar]:`).
    let definition = line
        .strip_suffix(':')
        .is_some_and(|label| ends_definition_label(label_carry, label.trim_end_matches([' ', '\t'])));
    inline || definition
}

/// Whether `text` ends a reference definition's label, so the colon that
/// follows (not part of `text`) opens its destination. A carried opener means
/// the label began on an earlier line; otherwise it starts this line, up to
/// three spaces of indentation.
fn ends_definition_label(label_carry: usize, text: &str) -> bool {
    let Some(content) = text.strip_suffix(']') else {
        return false;
    };
    if label_depth(label_carry, content) == 0 {
        return false;
    }
    if label_carry > 0 {
        return true;
    }
    leading_spaces(text) <= 3 && text.trim_start_matches(' ').starts_with('[')
}

/// Whether the `<` at `start` is already the destination of an authored link —
/// `[a](<https://x>)` or a reference definition's `[a]: <https://x>` — so it is
/// normalized to a plain destination instead of an autolink rewrite (which
/// would put link syntax inside the destination and break the link the author
/// wrote).
fn is_link_destination(text: &str, start: usize, label_carry: usize) -> bool {
    let before = text[..start].trim_end_matches([' ', '\t']);
    // Inline link: a label's `](` immediately before the destination's `<`.
    if before
        .strip_suffix("](")
        .is_some_and(|label| label_depth(label_carry, label) > 0)
    {
        return true;
    }
    // Reference definition: up to three spaces, the label, `:`, whitespace.
    before
        .strip_suffix(':')
        .is_some_and(|label| ends_definition_label(label_carry, label.trim_end_matches([' ', '\t'])))
}

/// Whether `uri` is an autolink by CommonMark §6.4's operational rule: a scheme
/// (2–32 characters, an ASCII letter first, then letters, digits, `+`, `.` or
/// `-`), a colon, then characters of which none is control, whitespace, `<` or
/// `>`. That rule is broader than RFC 3986, and it is the one renderers apply,
/// so `|` and the like belong to the URI here; [`explicit_link`] neutralizes
/// whatever the card's own grammars would misread.
fn is_autolink_uri(uri: &str) -> bool {
    let Some((scheme, rest)) = uri.split_once(':') else {
        return false;
    };
    // CommonMark: 2–32 characters, an ASCII letter first, then letters,
    // digits, `+`, `.` or `-`.
    if !(2..=32).contains(&scheme.len()) {
        return false;
    }
    let mut chars = scheme.chars();
    if !chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        || !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
    {
        return false;
    }
    // CommonMark allows the rest to be empty (`<mailto:>`), so it is not a
    // rejection reason.
    rest.chars()
        .all(|c| !c.is_control() && !c.is_whitespace() && !matches!(c, '<' | '>'))
}

/// A character a URI carries unencoded: unreserved, the gen-delims and
/// sub-delims of RFC 3986, and `%` for a percent-encoded octet — plus a
/// non-ASCII character that is neither control nor whitespace, since a Chinese
/// reply links an IRI (`/wiki/中文`). Every other character is what
/// [`explicit_link`] percent-encodes in the destination.
fn is_uri_char(c: char) -> bool {
    if !c.is_ascii() {
        return !c.is_control() && !c.is_whitespace();
    }
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            '-' | '.'
                | '_'
                | '~'
                | ':'
                | '/'
                | '?'
                | '#'
                | '['
                | ']'
                | '@'
                | '!'
                | '$'
                | '&'
                | '\''
                | '('
                | ')'
                | '*'
                | '+'
                | ','
                | ';'
                | '='
                | '%'
        )
}

/// Characters a normalized URL can carry in a query even though RFC 3986 does
/// not list them as URI characters: kept verbatim so an explicit destination
/// resolves to the same resource rather than a percent-encoded variant.
fn is_destination_char(c: char) -> bool {
    is_uri_char(c) || matches!(c, '{' | '}' | '^')
}

/// Rewrite the markdown image starting at `start` (the `!`) into a plain
/// link: `![alt](dest)` → `[alt](dest)`. Returns the byte offset just past
/// the image and the rewritten text, or `None` when the span is not a
/// well-formed image (leave it alone — it is text, not an image).
fn image_span(line: &str, start: usize) -> Option<(usize, String)> {
    let alt_end = line[start + 2..].find(']').map(|at| start + 2 + at)?;
    let dest_start = alt_end + 1;
    if !line[dest_start..].starts_with('(') {
        return None;
    }
    let alt = line[start + 2..alt_end].replace('<', LESS_THAN_ESCAPE);
    let mut depth = 0usize;
    let mut escaped = false;
    for (offset, c) in line[dest_start..].char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' => escaped = true,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    let end = dest_start + offset + 1;
                    return Some((
                        end,
                        format!("[{alt}]({})", &line[dest_start + 1..dest_start + offset]),
                    ));
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A closed inline code span is literal text: `<` keeps its authored shape
    /// and images are not downgraded. Observed 2026-10-04 (#519) on a live
    /// card: the platform does not decode entities inside code spans, so the
    /// escape there was displayed as the escape itself.
    #[test]
    fn inline_code_spans_pass_through_verbatim() {
        for line in [
            "a `<read_file>` b",
            "`<at id=x></at>`",
            "看 `<number_tag>` 和 `<link>`",
            "`![x](./x.png)`",
            "`&#60;`",
            "x `<a>` y `<b>` z",
        ] {
            assert_eq!(escape_line(line), line, "{line:?}");
        }
    }

    /// Outside spans the existing rewrites still apply: `<` is escaped and an
    /// image becomes a link.
    #[test]
    fn text_outside_spans_is_still_rewritten() {
        assert_eq!(
            escape_line("a <number_tag> b ![x](./x.png)"),
            "a &#60;number_tag> b [x](./x.png)"
        );
        assert_eq!(escape_line("`<a>` <b>"), "`<a>` &#60;b>");
    }

    /// A model-written CommonMark autolink (#1175) rewrites to an explicit
    /// link: the `<` escape would decode back to a literal `<` and leave the
    /// trailing `>` for Feishu's bare-URL detection to swallow. A scheme-less
    /// Feishu tag stays escaped, and a malformed URI is left to the escape.
    #[test]
    fn a_model_written_autolink_becomes_an_explicit_link() {
        assert_eq!(
            CardMarkdown::new().clean("见 <https://example.com/x>"),
            "见 [https://example.com/x](https://example.com/x)"
        );
        assert_eq!(
            escape_line("<http://a.example/p?q=1> 和 <mailto:dev@example.com>"),
            "[http://a.example/p?q=1](http://a.example/p?q=1) 和 \
             [mailto:dev@example.com](mailto:dev@example.com)"
        );
        // Only an unbalanced pair can end the destination early, so only that
        // needs an escape; the balanced form is already the exact target.
        assert_eq!(
            escape_line("<https://en.wikipedia.org/wiki/Foo_(bar)>"),
            "[https://en.wikipedia.org/wiki/Foo&#95;(bar)](https://en.wikipedia.org/wiki/Foo_(bar))"
        );
        assert_eq!(
            escape_line("a <number_tag> b <link> c"),
            "a &#60;number_tag> b &#60;link> c"
        );
        for malformed in [
            "<>",
            "<a:b>",
            "<abcdefghijklmnopqrstuvwxyzabcdefg:x>",
            "<https://a b>",
            "<https://a\tb>",
            "<https://a",
        ] {
            assert_eq!(
                escape_line(malformed),
                malformed.replace('<', "&#60;"),
                "{malformed:?}"
            );
        }
    }

    /// A URI with markdown-significant or destination-closing characters still
    /// renders as a link: the label keeps the URI's text (a significant
    /// character becomes its entity) and an unbalanced parenthesis is
    /// backslash-escaped in the destination, which CommonMark unescapes to the
    /// exact same target. A character no URI grammar carries unencoded becomes
    /// its percent-encoded octet, and a backslash-escaped `<` is literal text,
    /// not an autolink, and keeps the escape.
    #[test]
    fn an_autolink_with_unsafe_uri_characters_still_renders_as_a_link() {
        assert_eq!(
            escape_line("<https://example.com/a)>"),
            "[https://example.com/a)](https://example.com/a\\))"
        );
        // The character set is CommonMark's operational rule, so these are
        // autolinks. The label entity keeps a `|` from splitting a table cell.
        assert_eq!(
            escape_line("<https://example.com/a|b>"),
            "[https://example.com/a&#124;b](https://example.com/a%7Cb)"
        );
        assert_eq!(
            escape_line("<https://example.com/a`b\\c{d>"),
            "[https://example.com/a&#96;b&#92;c{d](https://example.com/a%60b%5Cc%7Bd)"
        );
        assert_eq!(
            escape_line("<https://example.com/a(b>"),
            "[https://example.com/a(b](https://example.com/a\\(b)"
        );
        assert_eq!(
            escape_line("<https://example.com/a_(b)>"),
            "[https://example.com/a&#95;(b)](https://example.com/a_(b))"
        );
        assert_eq!(
            escape_line("<https://example.com/a[b]$c&d'e~f>"),
            "[https://example.com/a&#91;b&#93;$c&amp;d'e&#126;f]\
             (https://example.com/a[b]$c&d'e~f)"
        );
        assert_eq!(
            escape_line("<https://zh.wikipedia.org/wiki/中文>"),
            "[https://zh.wikipedia.org/wiki/中文](https://zh.wikipedia.org/wiki/中文)"
        );
        assert_eq!(
            escape_line(r"\<https://example.com/x>"),
            r"\&#60;https://example.com/x>"
        );
        // An escaped `<` is no autolink, so its `[` still opens a label and
        // the second span is the authored link's destination.
        assert_eq!(
            escape_line(r"\<https://x/[a>](<https://example.com/y>)"),
            r"\&#60;https://x/[a>](https://example.com/y)"
        );
    }

    /// A `<url>` that is already a link's DESTINATION is normalized to the
    /// plain form (#1235): Feishu does not implement CommonMark's angle-bracket
    /// destination, so the escaped `<` decodes back to a bogus external-app
    /// target. A bare autolink in prose parentheses is still rewritten.
    #[test]
    fn an_authored_link_destination_is_normalized() {
        assert_eq!(
            escape_line("[docs](<https://example.com/x>)"),
            "[docs](https://example.com/x)"
        );
        assert_eq!(
            escape_line("[docs]( <https://example.com/x>)"),
            "[docs]( https://example.com/x)"
        );
        assert_eq!(
            escape_line("[docs]: <https://example.com/x>"),
            "[docs]: https://example.com/x"
        );
        assert_eq!(
            escape_line("见 (<https://example.com/x>)"),
            "见 ([https://example.com/x](https://example.com/x))"
        );
        // An empty label is still a link label.
        assert_eq!(
            escape_line("[](<https://example.com/x>)"),
            "[](https://example.com/x)"
        );
        // A `](` with no `[` opener is prose, not a link: the autolink is real —
        // including after a link that already closed.
        assert_eq!(
            escape_line("literal](<https://example.com/x>)"),
            "literal]([https://example.com/x](https://example.com/x))"
        );
        assert_eq!(
            escape_line("[a](x)](<https://example.com/x>)"),
            "[a](x)]([https://example.com/x](https://example.com/x))"
        );
        // Brackets that are code-span or autolink CONTENT do not open a label.
        assert_eq!(
            escape_line("`[`x](<https://example.com/x>)"),
            "`[`x]([https://example.com/x](https://example.com/x))"
        );
        assert_eq!(
            escape_line("<https://x/[a> ](<https://example.com/x>)"),
            "[https://x/&#91;a](https://x/[a) ]([https://example.com/x](https://example.com/x))"
        );
        assert_eq!(
            escape_line(r"\[docs](<https://example.com/x>)"),
            r"\[docs]([https://example.com/x](https://example.com/x))"
        );
    }

    /// CommonMark allows one line ending in a link destination's gap: a `<uri>`
    /// opening the line after `](` is still that link's destination and is
    /// normalized. A line that only looks similar — the gap closed on an
    /// earlier line — is prose again.
    #[test]
    fn an_autolink_destination_on_the_next_line_is_normalized() {
        assert_eq!(
            CardMarkdown::new().clean("[docs](\n<https://example.com/x>)"),
            "[docs](\nhttps://example.com/x)"
        );
        assert_eq!(
            CardMarkdown::new().clean("[docs](  \n  <https://example.com/x> )"),
            "[docs](  \n  https://example.com/x )"
        );
        assert_eq!(
            CardMarkdown::new().clean("<https://example.com/x>\n见 <https://example.com/y>"),
            "[https://example.com/x](https://example.com/x)\n见 \
             [https://example.com/y](https://example.com/y)"
        );
        // A fence between the two lines closes the gap.
        assert_eq!(
            CardMarkdown::new().clean("[docs](\n```\nx\n```\n<https://example.com/x>"),
            "[docs](\n```\nx\n```\n[https://example.com/x](https://example.com/x)"
        );
        // A label may span the line break: the opener on the first line still
        // makes the second line's `](` a destination.
        assert_eq!(
            CardMarkdown::new().clean("[docs\nmore](<https://example.com/x>)"),
            "[docs\nmore](https://example.com/x)"
        );
        // A reference definition's destination may also open the next line,
        // and its label may itself span lines.
        assert_eq!(
            CardMarkdown::new().clean("[a]:\n<https://example.com/x>"),
            "[a]:\nhttps://example.com/x"
        );
        assert_eq!(
            CardMarkdown::new().clean("[foo\nbar]: <https://example.com/x>"),
            "[foo\nbar]: https://example.com/x"
        );
        // A definition must start its line: the same brackets mid-line leave
        // the autolink to rewrite.
        assert_eq!(
            escape_line("text [x]: <https://example.com/x>"),
            "text [x]: [https://example.com/x](https://example.com/x)"
        );
        // A blank line ends the paragraph, so the carry resets.
        assert_eq!(
            CardMarkdown::new().clean("[a](\n\n<https://example.com/x>"),
            "[a](\n\n[https://example.com/x](https://example.com/x)"
        );
        // Without a `[` opener the `](` is prose, so the next line's autolink
        // is genuine and rewrites (#1233 gate, round 2).
        assert_eq!(
            CardMarkdown::new().clean("literal](\n<https://example.com/x>"),
            "literal](\n[https://example.com/x](https://example.com/x)"
        );
        assert_eq!(
            CardMarkdown::new().clean("\\[docs](\n<https://example.com/x>"),
            "\\[docs](\n[https://example.com/x](https://example.com/x)"
        );
    }

    /// The rewrite obeys the code contexts like every other rule: a fenced
    /// block and an inline span keep the authored autolink, because the
    /// platform renders code literally.
    #[test]
    fn autolinks_inside_code_keep_their_authored_shape() {
        assert_eq!(
            CardMarkdown::new().clean(
                "```\n<https://example.com/x>\n```\n看 `<https://example.com/x>` 和 <https://example.com/x>"
            ),
            "```\n<https://example.com/x>\n```\n看 `<https://example.com/x>` 和 \
             [https://example.com/x](https://example.com/x)"
        );
    }

    /// The card-splitter measure follows the rewrite: charging the raw text
    /// would under-count a card that carries an expanded autolink (#1175).
    #[test]
    fn serialized_len_charges_the_rewritten_autolink() {
        let text = "见 <https://example.com/x>";
        let rendered = "见 [https://example.com/x](https://example.com/x)";
        assert_eq!(
            serialized_len(text),
            serde_json::to_string(rendered).unwrap().len() - 2,
            "the measure follows the rewrite, not the raw text"
        );
    }

    /// An authored link destination is measured exactly as the card writes it —
    /// normalized to the plain form (#1235), not as an escape or a duplicated
    /// link.
    #[test]
    fn serialized_len_measures_a_link_destination_as_the_normalized_form() {
        let text = "[文](<https://x/中文>)";
        let cleaned = CardMarkdown::new().clean(text);
        assert_eq!(cleaned, "[文](https://x/中文)");
        assert_eq!(
            serialized_len(text),
            serde_json::to_string(&cleaned).unwrap().len() - 2
        );
    }

    /// A pointy link destination is normalized to the plain form Feishu parses
    /// (issue #1235): the platform does not implement CommonMark's
    /// angle-bracket destination, so the escaped `<` decodes back and a tap
    /// opens a bogus external app instead of the authored URL.
    #[test]
    fn an_authored_pointy_link_destination_is_normalized() {
        assert_eq!(
            CardMarkdown::new().clean("[docs](<https://example.com/dest>)"),
            "[docs](https://example.com/dest)"
        );
        // A reference definition normalizes the same way — and is never
        // rewritten into a nested link inside the destination.
        assert_eq!(
            CardMarkdown::new().clean("[docs]: <https://example.com/dest>"),
            "[docs]: https://example.com/dest"
        );
        // A destination on the line after `](` is the same link.
        assert_eq!(
            CardMarkdown::new().clean("[docs](\n<https://example.com/dest>)"),
            "[docs](\nhttps://example.com/dest)"
        );
        // A destination the URI grammar does not carry is percent-encoded (a
        // space included), and an unbalanced parenthesis is backslash-escaped,
        // so the target stays the authored resource. A non-ASCII character an
        // IRI carries stays verbatim (`is_uri_char`).
        assert_eq!(
            CardMarkdown::new().clean("[文档](<https://example.com/中文 路径>)"),
            "[文档](https://example.com/中文%20路径)"
        );
        assert_eq!(
            CardMarkdown::new().clean("[a](<https://example.com/a)b>)"),
            "[a](https://example.com/a\\)b)"
        );
        // A backslash-escaped `>` inside the destination is content, not its
        // end, and is percent-encoded like any character a URI cannot carry.
        assert_eq!(
            CardMarkdown::new().clean(r"[a](<https://example.com/a\>b>)"),
            "[a](https://example.com/a%3Eb)"
        );
        // Only ASCII punctuation may be backslash-escaped (CommonMark §2.4):
        // before anything else the backslash is literal destination content, so
        // the target keeps it (encoded) instead of silently dropping it.
        assert_eq!(
            CardMarkdown::new().clean(r"[a](<https://example.com/a\q>)"),
            "[a](https://example.com/a%5Cq)"
        );
        // An unterminated pointy destination closes on no line: the `<` keeps
        // its escape rather than inventing a target.
        assert_eq!(
            CardMarkdown::new().clean("[a](<https://example.com/x"),
            "[a](&#60;https://example.com/x"
        );
        // Code contexts keep the authored text unchanged.
        assert_eq!(
            CardMarkdown::new().clean("```\n[a](<https://example.com/x>)\n```"),
            "```\n[a](<https://example.com/x>)\n```"
        );
        assert_eq!(
            CardMarkdown::new().clean("`[a](<https://example.com/x>)`"),
            "`[a](<https://example.com/x>)`"
        );
    }

    /// CommonMark pairing: a run of `n` backticks closes at the next run of
    /// exactly `n`; runs of other lengths are span content.
    #[test]
    fn code_span_pairing_matches_run_lengths() {
        assert_eq!(escape_line("`` a ` <x> ``"), "`` a ` <x> ``");
        assert_eq!(escape_line("`a `` <x> `"), "`a `` <x> `");
        assert_eq!(escape_line("``a `` <x>``"), "``a `` &#60;x>``");
    }

    /// Unpaired runs are literal text, not a span: what follows is escaped as
    /// usual (conservative — an opener needs its closer to be trusted).
    #[test]
    fn unpaired_backticks_leave_the_text_escaped() {
        assert_eq!(escape_line("`open <number_tag> b"), "`open &#60;number_tag> b");
        assert_eq!(escape_line("``"), "``");
    }

    /// A failed backtick string is literal as a WHOLE: its suffix must never
    /// be retried as a delimiter, or it could pair with a later run and pass
    /// raw `<` through as span content (the maximal run is the delimiter,
    /// CommonMark 0.31 §6.2).
    #[test]
    fn a_failed_run_is_never_split_into_a_delimiter() {
        assert_eq!(escape_line("``a <number_tag> `"), "``a &#60;number_tag> `");
    }

    /// Backslash escapes are consumed before backtick pairing: an odd run
    /// escapes the backtick, an even run leaves it a delimiter. A backslash
    /// does NOT shield a closer inside a span.
    #[test]
    fn backslash_escapes_follow_commonmark() {
        assert_eq!(escape_line(r"\`<x>\`"), r"\`&#60;x>\`");
        assert_eq!(escape_line(r"\\`<x>`"), r"\\`<x>`");
        assert_eq!(escape_line(r"`a\` <x> `"), r"`a\` &#60;x> `");
    }

    /// A span crossing a line break is never trusted: both runs stay unmatched
    /// per line and the content is escaped conservatively.
    #[test]
    fn spans_crossing_lines_are_escaped_conservatively() {
        assert_eq!(
            CardMarkdown::new().clean("`open <number_tag>\nmore` <link>"),
            "`open &#60;number_tag>\nmore` &#60;link>"
        );
    }

    /// The whole-blob entry point (`clean`): a span survives while a later
    /// plain line is still sanitized.
    #[test]
    fn clean_keeps_spans_verbatim_and_escapes_plain_text() {
        assert_eq!(
            CardMarkdown::new().clean("看 `<read_file>` 变体\n\n<number_tag>"),
            "看 `<read_file>` 变体\n\n&#60;number_tag>"
        );
    }

    /// A tail cut inside a fenced code block (spec #561, ticket #563): the
    /// lead reopens the fence, so the tail's code stays code and the text
    /// after the original closer is not swallowed by an unclosed fence.
    #[test]
    fn a_tail_cut_inside_a_fence_reopens_it() {
        // The opener's own run length is the lead's: a shorter opener could be
        // closed by a run the code legitimately contains.
        assert_eq!(
            neutralize_tail("说明\n```python\nprint(1)\n", "print(2)\n```\n后的文字").as_deref(),
            Some("```\n")
        );
        assert_eq!(
            neutralize_tail("````\ncode\n", "more\n````\ntail").as_deref(),
            Some("````\n")
        );
        // A closed fence (or no fence at all) leaves the tail standing alone.
        assert_eq!(neutralize_tail("```\ncode\n```\n", "尾"), None);
        assert_eq!(neutralize_tail("普通文字\n", "更多文字"), None);
        assert_eq!(neutralize_tail("", "从零开始"), None);

        // The neutralized tail renders as code followed by plain text; the
        // naive cut would leave the fence open and swallow the after-text.
        let lead = neutralize_tail("说明\n```python\nprint(1)\n", "print(2)\n```\n后的文字").unwrap();
        assert_eq!(
            CardMarkdown::new().clean(&format!("{lead}print(2)\n```\n后的文字")),
            "```\nprint(2)\n```\n后的文字"
        );
        assert_eq!(
            CardMarkdown::new().clean("print(2)\n```\n后的文字"),
            "print(2)\n```\n后的文字",
            "without the lead the fence stays open — the mangling the lead prevents"
        );
    }

    /// A tail cut inside a markdown table (spec #561, ticket #563): the lead
    /// repeats the table's header and delimiter, so the remaining body rows
    /// parse as the table they continue instead of stray pipe text.
    #[test]
    fn a_tail_cut_inside_a_table_repeats_the_header() {
        let prefix = "| 名称 | 值 |\n|---|---|\n| 一 | 1 |\n";
        assert_eq!(
            neutralize_tail(prefix, "| 二 | 2 |\n\n尾注").as_deref(),
            Some("| 名称 | 值 |\n|---|---|\n")
        );
        // Cut between the header and the delimiter: the header alone is the
        // lead (the suffix carries the delimiter).
        assert_eq!(
            neutralize_tail("| 名称 | 值 |\n", "|---|---|\n| 一 | 1 |").as_deref(),
            Some("| 名称 | 值 |\n")
        );
        // A table that ended before the cut (blank line) needs no lead, and a
        // suffix that no longer carries a row is plain text.
        assert_eq!(
            neutralize_tail("| a | b |\n|---|---|\n| 1 | 2 |\n\n", "尾注"),
            None
        );
        assert_eq!(neutralize_tail(prefix, "尾注"), None);
        // A closed table's remaining rows render as the same table.
        let lead = neutralize_tail(prefix, "| 二 | 2 |\n").unwrap();
        assert_eq!(
            CardMarkdown::new().clean(&format!("{lead}| 二 | 2 |")),
            "| 名称 | 值 |\n|---|---|\n| 二 | 2 |"
        );
    }

    /// A blob split across elements (issue #1096): a fence crossing the
    /// budget must leave no chunk starting inside code and none ending inside
    /// a fence. Every chunk is self-contained, so the code lines render
    /// verbatim (the sanitizer leaves them alone inside the fence) and the
    /// prose after the original closer is escaped as prose (outside it).
    #[test]
    fn a_fence_crossing_the_element_budget_stays_self_contained() {
        let code: String = (0..200).map(|i| format!("print(<{i}>)  # 一行代码\n")).collect();
        let text = format!("说明\n```python\n{code}```\n后的 <文字>");
        let chunks = split_construct_aware(&text, 3000);
        assert!(chunks.len() > 1, "the fixture must cross the budget");
        for chunk in &chunks {
            assert!(
                chunk.chars().count() <= 3000,
                "chunk over the element budget: {} chars",
                chunk.chars().count()
            );
            assert_eq!(neutralize_tail(chunk, "尾"), None, "a chunk ends inside a fence");
        }
        let rendered: String = chunks
            .iter()
            .map(|chunk| CardMarkdown::new().clean(chunk))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            rendered.contains("print(<199>)"),
            "a code line rendered as prose (its `<` escaped): {rendered}"
        );
        assert!(
            rendered.contains("&#60;文字>"),
            "prose swallowed into a code block: {rendered}"
        );
    }

    /// A run wider than an element is truncated to the cap before the split, so
    /// the fence fits one element twice and the text stays bounded (#1305,
    /// #1309).
    #[test]
    fn an_over_long_fence_run_is_clamped_before_the_split() {
        let run = "`".repeat(6_000);
        let text = format!("{run}\n<foo>\n{run}\n\n后的 <文字>");
        let chunks = split_construct_aware(&text, budget::CARD_ELEMENT.max);
        assert_eq!(chunks.len(), 1, "the clamped run is one element: {chunks:?}");
        assert_eq!(
            chunks[0].matches('`').count(),
            4 * FENCE_RUN_CAP,
            "each run is clamped and closed: {:?}",
            chunks[0]
        );
        let rendered = CardMarkdown::new().clean(&chunks[0]);
        assert!(
            rendered.contains("&#60;文字>"),
            "prose behind the clamped runs is escaped: {rendered}"
        );
    }

    /// The cleaner is the other entry point to a parse, and it clamps before it
    /// classifies a line (the compaction fold body reaches only the splitter).
    #[test]
    fn the_cleaner_clamps_a_fence_run_before_classifying_it() {
        let capped = "`".repeat(FENCE_RUN_CAP);
        assert_eq!(
            CardMarkdown::new().clean(&"`".repeat(6_000)),
            format!("{capped}\n{capped}"),
            "the open run is truncated and closed"
        );
    }

    /// Only the run itself is replaced: a fence's indentation and info string
    /// are content, and neither moves.
    #[test]
    fn the_clamp_keeps_indentation_and_the_info_string() {
        let run = "`".repeat(FENCE_RUN_CAP * 4);
        let capped = "`".repeat(FENCE_RUN_CAP);
        assert_eq!(
            clamp_fence_runs(&format!("  {run}python\nb")).as_ref(),
            format!("  {capped}python\n{capped}\nb"),
            "the indented opener keeps its indentation and info string"
        );
    }

    /// A run that is not fence syntax keeps every tick: four or more leading
    /// spaces is an indented code block, a run that does not start its line is
    /// inline content, and a run inside an open fence is code content unless it
    /// closes the block (a sample that SHOWS a wide run must survive).
    #[test]
    fn a_run_that_is_not_fence_syntax_keeps_its_ticks() {
        let wide = "`".repeat(FENCE_RUN_CAP * 10);
        for line in [
            format!("    {wide}"),
            format!("prose {wide} more"),
            format!("```\n{wide}x\n```"),
        ] {
            assert_eq!(
                clamp_fence_runs(&line).as_ref(),
                line,
                "a content run was clamped: {line:?}"
            );
        }
    }

    /// An over-long opener that never closes would leave the rest of the text
    /// as code — and then the sanitizer leaves its `<` unescaped, which is the
    /// gap this whole transform exists to close. The clamp closes the fence it
    /// truncated, so the text after the run is prose and is escaped (#1309).
    #[test]
    fn an_unclosed_over_long_run_leaves_the_text_after_it_as_prose() {
        let text = format!("{}\n<foo>", "`".repeat(6_000));
        let cleaned = CardMarkdown::new().clean(&text);
        assert!(
            cleaned.contains("&#60;foo>"),
            "text behind an unclosed run stayed code: {cleaned}"
        );
    }

    /// A second wide run after a clamped one must not become the next opener
    /// and re-swallow the text: each clamped opener arrives already closed, so
    /// the swallow ends instead of moving down the document (#1309's fixture
    /// with two degenerate lines).
    #[test]
    fn a_second_wide_run_after_a_clamped_one_cannot_reopen_the_swallow() {
        let text = format!("{}\n{}\n<foo>", "`".repeat(6_000), "`".repeat(100));
        let cleaned = CardMarkdown::new().clean(&text);
        assert!(
            cleaned.contains("&#60;foo>"),
            "text behind two clamped runs stayed code: {cleaned}"
        );
    }

    /// The fence a too-long table is wrapped in is sized from the table's
    /// longest run. A row carrying a long run must not choose a fence the
    /// splitter can no longer re-establish, so the region's runs are capped
    /// before the fence is chosen (#1309).
    #[test]
    fn a_fenced_table_uses_a_capped_fence_and_keeps_its_row() {
        let row = format!("| {} | ok |\n", "`".repeat(3_000));
        let table = format!("| 名称 | 值 |\n|---|---|\n{row}");
        let chunks = split_construct_aware(&table, budget::CARD_ELEMENT.max);
        for chunk in &chunks {
            assert!(
                chunk.chars().count() <= budget::CARD_ELEMENT.max,
                "chunk over the element budget: {} chars",
                chunk.chars().count()
            );
            let longest = chunk.split(|c: char| c != '`').map(str::len).max().unwrap_or(0);
            assert!(
                longest <= 3_000,
                "the row's own run must survive the split: {longest} ticks"
            );
        }
        assert!(
            chunks[0].starts_with(&"`".repeat(FENCE_RUN_CAP)),
            "the table is fenced at the cap: {:?}",
            chunks[0]
        );
        // Every authored tick is still in the output: the fence adds its own.
        let ticks: usize = chunks.iter().map(|chunk| chunk.matches('`').count()).sum();
        assert!(ticks >= 3_000, "the row's ticks were clamped away: {ticks} ticks");
    }

    /// The card's real order — clean the WHOLE blob, then split — is what
    /// `CardBuilder::with_text` and both fold-body surfaces do, and it is the
    /// order every per-chunk test missed (#1307): the sanitizer decides
    /// code-vs-prose once, over the whole text, so no element the splitter
    /// returns may contradict it. Cleaning an element a second time changes
    /// nothing exactly when the split carried the constructs the cleaner
    /// relied on — the property the raw `<` leak violated.
    #[test]
    fn a_cleaned_blob_split_afterwards_keeps_every_escape_the_cleaner_made() {
        let long = "`".repeat(6_000);
        let code: String = (0..200).map(|i| format!("print(<{i}>)  # 一行代码\n")).collect();
        let fixtures = [
            (
                "a matched over-long fence",
                format!("{long}\n<foo>\n{long}\n\n后的 <文字>"),
                "&#60;foo>",
            ),
            (
                "an unclosed over-long fence",
                format!("{long}\n<foo>\n\n后的 <文字>"),
                "&#60;foo>",
            ),
            (
                "a later fence after a long run",
                format!("{long}\n一行\n{long}\n```python\n{code}```\n后的 <文字>"),
                "print(<199>)",
            ),
            (
                "a table after a long run",
                format!("{long}\n\n{long}\n\n| 名称 | 值 |\n|---|---|\n| 一 | 1 |\n\n后的 <文字>"),
                "| 一 | 1 |",
            ),
        ];
        for (label, text, kept) in fixtures {
            let cleaned = CardMarkdown::new().clean(&text);
            let chunks = split_construct_aware(&cleaned, budget::CARD_ELEMENT.max);
            assert!(
                chunks.len() <= 6,
                "{label}: the split exploded: {} chunks",
                chunks.len()
            );
            for chunk in &chunks {
                assert!(
                    chunk.chars().count() <= budget::CARD_ELEMENT.max,
                    "{label}: chunk over the element budget: {} chars",
                    chunk.chars().count()
                );
                assert_eq!(
                    CardMarkdown::new().clean(chunk),
                    *chunk,
                    "{label}: an element is not self-contained — cleaning it again changes it: {chunk:?}"
                );
            }
            let rendered: String = chunks
                .iter()
                .map(|chunk| CardMarkdown::new().clean(chunk))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                rendered.contains(kept),
                "{label}: code rendered as prose: {rendered}"
            );
            assert!(
                rendered.contains("&#60;文字>"),
                "{label}: prose swallowed into a code block: {rendered}"
            );
        }
    }

    /// A chunk boundary is a line boundary whenever the budget allows one, so
    /// an opener or closer is never cut mid-token (issue #1096). Only a line
    /// longer than the budget itself falls back to a character cut.
    #[test]
    fn chunking_prefers_line_boundaries() {
        let text = format!("第一行\n第二行\n{}", "长".repeat(30));
        let chunks = split_construct_aware(&text, 6);
        assert_eq!(
            chunks[0], "第一行\n",
            "a cut lands on the line end, not mid-token"
        );
        assert_eq!(chunks[1], "第二行\n");
        assert_eq!(chunks[2], "长".repeat(6), "a long line falls back to a char cut");
    }

    /// A table too long for one element is fenced by the chunker itself (issue
    /// #1098): a raw-markdown caller (the compaction fold body) has no cleaner
    /// to fence it first, and repeating the header on every chunk would count
    /// each repeat as another native table — the platform caps tables per card.
    #[test]
    fn a_table_too_long_for_one_element_is_fenced_by_the_chunker() {
        let row = format!("| {} | 值 |\n", "长".repeat(100));
        let table = format!("| 名称 | 值 |\n|---|---|\n{}", row.repeat(30));
        assert!(
            native_table_len(&table) > budget::CARD_ELEMENT.max,
            "the fixture must be too long for one element"
        );
        let chunks = split_construct_aware(&table, budget::CARD_ELEMENT.max);
        assert!(chunks.len() > 1, "the fixture must cross the budget");
        assert!(
            chunks[0].starts_with("```\n| 名称 | 值 |"),
            "the long table is one code block: {chunks:?}"
        );
        assert_eq!(
            chunks
                .iter()
                .filter(|chunk| chunk.contains("| 名称 | 值 |"))
                .count(),
            1,
            "the header must appear once, not once per element: {chunks:?}"
        );
        for chunk in &chunks {
            assert_eq!(
                neutralize_tail(chunk, "| 尾 | 值 |"),
                None,
                "a chunk ends inside a table"
            );
        }
    }

    /// A table the RAW length cannot keep whole is fenced even when the escaped
    /// measure fits: escaping downgrades an image (`![a](b)` → `[a](b)`), which
    /// shortens a row. Only the raw measure says the chunker must cut this one.
    #[test]
    fn a_table_the_raw_measure_cannot_keep_whole_is_fenced() {
        let table = "|a|\n|-|\n|![a](b)![a](b)![a](b)|";
        assert!(
            table.chars().count() > 30,
            "the raw table must outgrow the budget"
        );
        assert!(
            native_table_len(table) <= 30,
            "the escaped measure must still fit"
        );
        let chunks = split_construct_aware(table, 30);
        assert!(chunks[0].starts_with("```\n"), "the table is fenced: {chunks:?}");
        assert_eq!(
            chunks.iter().filter(|chunk| chunk.contains("|a|")).count(),
            1,
            "the header must not be repeated: {chunks:?}"
        );
    }

    /// A table the caller already fenced (the reply path cleans before it
    /// chunks) is not fenced a second time: the pre-pass leaves code alone.
    #[test]
    fn a_table_already_fenced_is_not_fenced_again() {
        let row = format!("| {} | 值 |\n", "长".repeat(100));
        let table = format!("| 名称 | 值 |\n|---|---|\n{}", row.repeat(30));
        let fenced = fenced_code(&table, None);
        let chunks = split_construct_aware(&fenced, budget::CARD_ELEMENT.max);
        assert!(chunks.len() > 1, "the fixture must cross the budget");
        for chunk in &chunks {
            assert!(
                !chunk
                    .lines()
                    .any(|line| line.len() > 3 && line.chars().all(|c| c == '`')),
                "the block was fenced twice: {chunk:?}"
            );
        }
    }

    /// A table that outgrows one element is fenced as code (issue #1096): the
    /// element chunker would otherwise repeat its header on the next element,
    /// and the platform caps native tables per card.
    #[test]
    fn a_table_too_long_for_one_element_is_fenced() {
        let row = format!("| {} | 值 |\n", "长".repeat(100));
        let table = format!("| 名称 | 值 |\n|---|---|\n{}", row.repeat(30));
        assert!(table.chars().count() > budget::CARD_ELEMENT.max);
        let cleaned = CardMarkdown::new().clean(&table);
        assert!(
            cleaned.starts_with("```\n"),
            "the long table is one code block: {cleaned:?}"
        );
        assert!(cleaned.contains("| 名称 | 值 |"), "the rows survive: {cleaned:?}");
    }

    /// A table that fits one element is moved whole to the next element rather
    /// than cut (issue #1096): a cut would repeat its header as a second table.
    #[test]
    fn a_fitting_table_moves_whole_to_the_next_element() {
        let prose = "说明。\n".repeat(400);
        let row = format!("| {} | 值 |\n", "x".repeat(50));
        let table = format!("| 名称 | 值 |\n|---|---|\n{}", row.repeat(10));
        let text = format!("{prose}{table}尾注");
        let chunks = split_construct_aware(&text, 1500);
        assert!(
            chunks
                .iter()
                .filter(|chunk| chunk.contains("| 名称 | 值 |"))
                .count()
                == 1,
            "the table must stay on one element: {chunks:?}"
        );
        for chunk in &chunks {
            assert_eq!(
                neutralize_tail(chunk, "| 尾 | 值 |"),
                None,
                "a chunk ends inside a table"
            );
        }
    }

    /// The gate's shape (issue #1096): four native tables and a fifth longer
    /// than the element budget. The fifth is code, so the card never carries a
    /// sixth native table.
    #[test]
    fn a_long_fifth_table_does_not_become_a_sixth_native_table() {
        let small = "| a | b |\n|---|---|\n| 1 | 2 |";
        let row = format!("| {} | 值 |\n", "x".repeat(120));
        let long = format!("| 长表 | 值 |\n|---|---|\n{}", row.repeat(30));
        let text = format!("{small}\n\n{small}\n\n{small}\n\n{small}\n\n{long}\n\n尾注");
        let cleaned = CardMarkdown::new().clean(&text);
        let chunks = split_construct_aware(&cleaned, budget::CARD_ELEMENT.max);
        let native: usize = chunks
            .iter()
            .map(|chunk| chunk.lines().filter(|line| *line == "| a | b |").count())
            .sum();
        assert_eq!(native, 4, "four native tables: {chunks:?}");
        let long_headers: usize = chunks
            .iter()
            .map(|chunk| chunk.matches("| 长表 | 值 |").count())
            .sum();
        assert_eq!(long_headers, 1, "the long table appears once: {chunks:?}");
        let long_chunk = chunks
            .iter()
            .find(|chunk| chunk.contains("| 长表 | 值 |"))
            .expect("the long table renders");
        let before = long_chunk
            .rsplit_once("| 长表 | 值 |")
            .map(|(before, _)| before)
            .unwrap();
        assert!(
            before.trim_end().ends_with("```"),
            "the long table renders as code: {long_chunk:?}"
        );
    }

    /// A prose line that merely contains a pipe directly above a table is not
    /// its header: the delimiter row names the real header, so a cut inside
    /// the table still repeats the right one (issue #1096).
    #[test]
    fn a_pipe_prose_line_does_not_hide_the_table_header() {
        let prefix = "参见 a | b 的说明\n| 名称 | 值 |\n|---|---|\n| 一 | 1 |\n";
        assert_eq!(
            neutralize_tail(prefix, "| 二 | 2 |\n").as_deref(),
            Some("| 名称 | 值 |\n|---|---|\n")
        );
        // The same prose line and table through the element chunker: the table
        // is moved whole, so its header is not split off.
        let prose = format!("{}参见 a | b 的说明\n", "说明。\n".repeat(300));
        let row = format!("| {} | 值 |\n", "x".repeat(50));
        let table = format!("| 名称 | 值 |\n|---|---|\n{}", row.repeat(10));
        let chunks = split_construct_aware(&format!("{prose}{table}尾注"), 1500);
        assert!(
            chunks.iter().any(|chunk| chunk.contains("| 名称 | 值 |")),
            "the table must render: {chunks:?}"
        );
        let header = "| 名称 | 值 |";
        let row = format!("| {} | 值 |", "x".repeat(50));
        assert_eq!(
            chunks.iter().filter(|chunk| chunk.contains(header)).count(),
            1,
            "the table header appears once: {chunks:?}"
        );
        for chunk in &chunks {
            if chunk.contains(&row) {
                assert!(
                    chunk.contains(header),
                    "table rows split off their header: {chunk:?}"
                );
            }
        }
    }

    /// A table closed by a blank line is NOT open (issue #1096): a separate
    /// table that follows on the tail must not inherit the previous header.
    #[test]
    fn a_table_closed_by_a_blank_line_is_not_reopened() {
        let prefix = "| 名称 | 值 |\n|---|---|\n| 一 | 1 |\n\n";
        assert_eq!(
            neutralize_tail(prefix, "| 其他 | 值 |\n|---|---|\n| 二 | 2 |"),
            None
        );
        // The same prefix without the blank line is a cut inside the table.
        assert_eq!(
            neutralize_tail(prefix.trim_end_matches('\n'), "| 一 | 2 |"),
            Some("| 名称 | 值 |\n|---|---|\n".to_string())
        );
    }

    /// A table directly under a paragraph (no blank line between them) is
    /// still a table at its own start (spec #561, review #569): the lead's
    /// backward scan must not cross the paragraph, or a cut inside the table
    /// gets no lead and the remaining rows render as literal pipe text.
    #[test]
    fn a_table_directly_after_a_paragraph_repeats_its_header() {
        let prefix = "前置段落文字。\n| 名称 | 值 |\n|---|---|\n| 一 | 1 |\n";
        let lead = neutralize_tail(prefix, "| 二 | 2 |\n").unwrap();
        assert_eq!(lead, "| 名称 | 值 |\n|---|---|\n");
        assert_eq!(
            CardMarkdown::new().clean(&format!("{lead}| 二 | 2 |")),
            "| 名称 | 值 |\n|---|---|\n| 二 | 2 |"
        );
        // Without the lead the leftover row renders as literal pipe text.
        assert_eq!(
            CardMarkdown::new().clean("| 二 | 2 |"),
            "| 二 | 2 |",
            "the mangling the lead prevents"
        );
    }

    /// A tail cut MID-HEADER (issue #570): the prefix's last line and the
    /// suffix's first line are one line. The lead must end at the cut with no
    /// newline, so the two halves join into the original header and the
    /// delimiter and rows that follow parse as the table they continue.
    #[test]
    fn a_tail_cut_inside_a_table_header_joins_at_the_cut() {
        let prefix = "| 名称 | Va";
        let suffix = "lue |\n|---|---|\n| 一 | 1 |\n";
        let lead = neutralize_tail(prefix, suffix).expect("a cut inside a header keeps the table");
        assert_eq!(lead, "| 名称 | Va", "the lead joins the suffix's first line");
        assert_eq!(
            CardMarkdown::new().clean(&format!("{lead}{suffix}")),
            "| 名称 | Value |\n|---|---|\n| 一 | 1 |\n"
        );
        // Without the join the header repeats as a second, unparseable row.
        assert_eq!(
            CardMarkdown::new().clean(&format!("{prefix}\n{suffix}")),
            "| 名称 | Va\nlue |\n|---|---|\n| 一 | 1 |\n",
            "the mangling the join prevents"
        );
    }

    /// A tail cut MID-DELIMITER (issue #570): the header is complete in the
    /// prefix, the delimiter row is split across the cut. The lead re-emits the
    /// header and the delimiter's own beginning, with no trailing newline, so
    /// the suffix's fragment completes the delimiter and the rows parse.
    #[test]
    fn a_tail_cut_inside_a_table_delimiter_joins_at_the_cut() {
        let prefix = "| 名称 | Value |\n|---|--";
        let suffix = "-|\n| 一 | 1 |\n";
        let lead = neutralize_tail(prefix, suffix).expect("a cut inside a delimiter keeps the table");
        assert_eq!(lead, "| 名称 | Value |\n|---|--");
        assert_eq!(
            CardMarkdown::new().clean(&format!("{lead}{suffix}")),
            "| 名称 | Value |\n|---|---|\n| 一 | 1 |\n"
        );
        // A cut before the delimiter has reached its first pipe leaves a
        // delimiter-shaped fragment that is still the table's own delimiter.
        let prefix = "| 名称 | Value |\n|---|";
        let suffix = "---|\n| 一 | 1 |\n";
        assert_eq!(
            neutralize_tail(prefix, suffix).as_deref(),
            Some("| 名称 | Value |\n|---|")
        );
        assert_eq!(
            CardMarkdown::new().clean(&format!("{prefix}{suffix}")),
            "| 名称 | Value |\n|---|---|\n| 一 | 1 |\n"
        );
    }

    /// A setext heading's `---` is not a table delimiter: a cut must be
    /// completed by the tail to count as one, so a prose line cut before its
    /// underline stays prose (#570).
    #[test]
    fn a_setext_underline_is_not_a_partial_table_delimiter() {
        assert_eq!(neutralize_tail("标题文字 | 带竖线\n--", "-\n正文"), None);
    }

    /// A cut inside the delimiter row before its first dash is still that
    /// delimiter: read alone the prefix's fragment looks like a header, so the
    /// tail-completed view has to win or the authored header is lost (#570).
    #[test]
    fn a_cut_inside_a_delimiter_before_its_first_dash_keeps_the_header() {
        let prefix = "| h |\n|";
        let suffix = "---|\n| b |\n";
        let lead = neutralize_tail(prefix, suffix).expect("the fragment is the delimiter");
        assert_eq!(lead, "| h |\n|");
        assert_eq!(
            CardMarkdown::new().clean(&format!("{lead}{suffix}")),
            "| h |\n|---|\n| b |\n"
        );
    }

    /// A header row (no outer pipes) cut before its first pipe: the fragment
    /// carries none, so only the tail completes it into the header (#570).
    #[test]
    fn a_cut_before_a_header_rows_first_pipe_joins_at_the_cut() {
        let prefix = "h";
        let suffix = " | v\n---|---\n| b | c |\n";
        let lead = neutralize_tail(prefix, suffix).expect("the fragment is the header");
        assert_eq!(lead, "h");
        assert_eq!(
            CardMarkdown::new().clean(&format!("{lead}{suffix}")),
            "h | v\n---|---\n| b | c |\n"
        );
    }

    /// A cut exactly on the newline after a complete header: the newline rides
    /// the tail, so the lead must not add one of its own (#570).
    #[test]
    fn a_cut_exactly_on_the_newline_keeps_the_tables_continuation() {
        let prefix = "| 名称 | 值 |";
        let suffix = "\n|---|---|\n| 一 | 1 |\n";
        assert_eq!(neutralize_tail(prefix, suffix).as_deref(), Some("| 名称 | 值 |"));
        assert_eq!(
            CardMarkdown::new().clean(&format!("{prefix}{suffix}")),
            "| 名称 | 值 |\n|---|---|\n| 一 | 1 |\n"
        );
    }

    /// A cut inside a BODY row keeps the table's own header: the tail's next
    /// delimiter-shaped line must not reframe the cut row as a new table's
    /// header, which would repeat a native table against the per-card cap
    /// (#570, #1096).
    #[test]
    fn a_cut_in_a_body_row_keeps_the_tables_own_header() {
        let prefix = "| a |\n|---|\n| b";
        let suffix = " |\n|---|\n| c |\n";
        assert_eq!(neutralize_tail(prefix, suffix).as_deref(), Some("| a |\n|---|\n"));
    }

    /// #1293: Feishu requires a fence at column 0; a fence indented under a
    /// list item is dropped from the delivered card. The cleaner hoists it out
    /// of the list's indentation and keeps the item's marker, so the step keeps
    /// its number and the code reaches the reader.
    #[test]
    fn a_fence_indented_under_a_list_step_is_hoisted_to_column_zero() {
        let text = "2. 在飞书里找 cola，发：\n   ```\n   /switch 01a23c88\n   ```\n3. 再发：\n";
        assert_eq!(
            CardMarkdown::new().clean(text),
            "2. 在飞书里找 cola，发：\n```\n/switch 01a23c88\n```\n3. 再发：\n"
        );
    }

    /// The same rule for a blockquote: Feishu drops a `>` nested under a list
    /// item, and renders it at column 0. The bullet stays, so the lead-in line
    /// keeps its list shape.
    #[test]
    fn a_quote_indented_under_a_list_bullet_is_hoisted_to_column_zero() {
        let text = "- 提权进程每 15 秒重试：\n  > `Error: start`\n- 下一条\n";
        assert_eq!(
            CardMarkdown::new().clean(text),
            "- 提权进程每 15 秒重试：\n> `Error: start`\n- 下一条\n"
        );
    }

    /// An indented quote outside a list is hoisted the same way: the platform
    /// still wants the `>` at the start of the line.
    #[test]
    fn a_quote_indented_outside_a_list_is_hoisted() {
        assert_eq!(CardMarkdown::new().clean("  > 引用\n正文\n"), "> 引用\n正文\n");
    }

    /// Every quote line loses its own indentation: a deeper-indented
    /// continuation (a wrapped quote) still has to start with `>`.
    #[test]
    fn a_mixed_indent_quote_loses_each_lines_indentation() {
        let text = "- 引用：\n  > 第一行\n    > 第二行\n- 下一条\n";
        assert_eq!(
            CardMarkdown::new().clean(text),
            "- 引用：\n> 第一行\n> 第二行\n- 下一条\n"
        );
    }

    /// CommonMark: a closing fence is indented at most three spaces; a
    /// four-space-indented run inside a fence is code content.
    #[test]
    fn a_closing_fence_is_indented_at_most_three_spaces() {
        assert!(closes_fence("   ```", 3));
        assert!(!closes_fence("    ```", 3));
    }

    /// The closing fence is hoisted to column 0 as well: an indented closer
    /// would leave the block open on the platform.
    #[test]
    fn a_hoisted_fence_closes_at_column_zero() {
        let text = "1. 步骤：\n   ```\n      ```\n2. 下一步\n";
        assert_eq!(
            CardMarkdown::new().clean(text),
            "1. 步骤：\n```\n```\n2. 下一步\n"
        );
    }

    /// A fence under a nested item (content column > 3) is hoisted when the
    /// blob carries its marker.
    #[test]
    fn a_deeply_indented_fence_in_a_nested_item_is_hoisted() {
        let text = "1. 外层\n   - 子项：\n     ```\n     cmd\n     ```\n2. 下一步\n";
        assert_eq!(
            CardMarkdown::new().clean(text),
            "1. 外层\n   - 子项：\n```\ncmd\n```\n2. 下一步\n"
        );
    }

    /// A top-level indented code block may contain list-shaped lines; they
    /// are code, so its fence must not be hoisted as live markdown.
    #[test]
    fn a_top_level_indented_code_block_is_not_read_as_a_list() {
        let text = "    - example\n        ```\n        literal\n        ```\n";
        assert_eq!(CardMarkdown::new().clean(text), text);
    }

    /// A nested marker at four spaces under an item is still a list item: the
    /// guard must not reject it just because the column is >= 4.
    #[test]
    fn a_nested_marker_indented_four_spaces_is_still_a_list_item() {
        let text = "1. 外层\n    - 子项：\n      ```\n      cmd\n      ```\n2. 下一步\n";
        assert_eq!(
            CardMarkdown::new().clean(text),
            "1. 外层\n    - 子项：\n```\ncmd\n```\n2. 下一步\n"
        );
    }

    /// An indented code block under a list item (four spaces past its
    /// content column) is code too; its fence is not hoisted.
    #[test]
    fn an_indented_code_block_under_a_list_item_is_not_hoisted() {
        let text = "1. 外层\n       - example\n       ```\n       literal\n       ```\n";
        assert_eq!(CardMarkdown::new().clean(text), text);
    }

    /// A quote continuation four spaces past the item's content column is an
    /// indented code block; the quote loop must stop before it.
    #[test]
    fn a_quote_continuation_past_the_item_block_is_not_hoisted() {
        let text = "1. item\n   > quoted\n       > literal\n";
        assert_eq!(
            CardMarkdown::new().clean(text),
            "1. item\n> quoted\n    > literal\n"
        );
    }

    /// Prose after a hoisted quote keeps the item's dedent, so a paragraph
    /// that follows a wrapped quote cannot stay indented.
    #[test]
    fn prose_after_a_hoisted_quote_is_dedented_with_the_item() {
        let text = "- 引用：\n  > 第一行\n    续写\n- 下一条\n";
        assert_eq!(
            CardMarkdown::new().clean(text),
            "- 引用：\n> 第一行\n  续写\n- 下一条\n"
        );
    }

    /// Code indentation is relative to the fence opener: only the list's own
    /// indent is removed.
    #[test]
    fn hoisting_preserves_code_indentation_relative_to_the_fence() {
        let text = "1. 步骤：\n   ```python\n   def f():\n       return 1\n   ```\n";
        assert_eq!(
            CardMarkdown::new().clean(text),
            "1. 步骤：\n```python\ndef f():\n    return 1\n```\n"
        );
    }

    /// Prose after the hoisted block is dedented too, so it cannot become an
    /// indented code block; the next step's marker is untouched.
    #[test]
    fn text_after_a_hoisted_fence_is_dedented_with_the_item() {
        let text = "1. 步骤：\n   ```\n   cmd\n   ```\n   然后看结果。\n2. 下一步\n";
        assert_eq!(
            CardMarkdown::new().clean(text),
            "1. 步骤：\n```\ncmd\n```\n然后看结果。\n2. 下一步\n"
        );
    }

    /// A fence body may contain list-shaped lines; they are code and must not
    /// change the list state or be dedented as items.
    #[test]
    fn a_fence_body_is_never_read_as_list_structure() {
        let text = "1. 步骤：\n   ```\n   2. 不是列表\n   - 不是列表\n   ```\n2. 下一步\n";
        assert_eq!(
            CardMarkdown::new().clean(text),
            "1. 步骤：\n```\n2. 不是列表\n- 不是列表\n```\n2. 下一步\n"
        );
    }

    /// An ordinary list without a nested block is byte-identical: the pass is
    /// not a general markdown rewriter.
    #[test]
    fn an_ordinary_list_is_left_alone() {
        let text = "1. 一\n2. 二\n   - 三\n3. 四\n";
        assert_eq!(CardMarkdown::new().clean(text), text);
    }

    /// A fence already at column 0 is the control case and stays untouched.
    #[test]
    fn a_column_zero_fence_is_left_alone() {
        let text = "2. 发：\n\n```\n/switch 01a23c88\n```\n\n3. 再发：\n";
        assert_eq!(CardMarkdown::new().clean(text), text);
    }

    /// An unclosed fence owns the remaining lines as code, exactly as
    /// CommonMark reads it; the pass must not re-interpret a list-shaped line
    /// inside it.
    #[test]
    fn an_unclosed_indented_fence_owns_the_rest_as_code() {
        let text = "1. 步骤：\n   ```\n   cmd\n2. 看起来像列表\n";
        assert_eq!(
            CardMarkdown::new().clean(text),
            "1. 步骤：\n```\ncmd\n2. 看起来像列表\n"
        );
    }

    /// Running the cleaner twice must not move a hoisted fence again.
    #[test]
    fn hoisting_list_blocks_is_idempotent() {
        let text = "2. 发：\n   ```\n   /switch 01a23c88\n   ```\n3. 再发：\n";
        let once = CardMarkdown::new().clean(text);
        assert_eq!(CardMarkdown::new().clean(&once), once);
    }

    /// Inline code spans for agent text pick a delimiter longer than every
    /// backtick run and pad when the content touches a backtick or both edge
    /// spaces, so the content stays literal and a bare URL is not an autolink.
    #[test]
    fn inline_code_literal_wraps_any_backtick_run() {
        assert_eq!(inline_code_literal("https://evil.test"), "`https://evil.test`");
        assert_eq!(inline_code_literal("a `b` c"), "``a `b` c``");
        assert_eq!(inline_code_literal("`edge`"), "`` `edge` ``");
        assert_eq!(inline_code_literal(" x "), "`  x  `");
        assert_eq!(inline_code_literal(""), "");
    }

    fn decoded_link_destination(markdown: &str) -> String {
        let start = markdown.find("](").expect("explicit link") + 2;
        let mut out = String::new();
        let mut chars = markdown[start..].chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => out.push(chars.next().expect("escaped destination character")),
                ')' => return out,
                other => out.push(other),
            }
        }
        panic!("unterminated link destination in {markdown:?}");
    }

    /// Agent-supplied link destinations preserve the exact target: Markdown
    /// structural punctuation is backslash-escaped (decoded back to the same
    /// URI), while reserved URL characters are not percent-encoded into a
    /// different resource. No nested link or early destination close remains.
    #[test]
    fn markdown_link_preserves_exact_destination_and_blocks_injection() {
        let malicious = "https://good.test/a)b[click](https://evil.test)";
        let link = markdown_link(malicious, malicious);
        assert_eq!(
            link,
            "[https://good.test/a&#41;b&#91;click&#93;&#40;https://evil.test&#41;](https://good.test/a\\)b\\[click\\]\\(https://evil.test\\))"
        );
        assert!(!link.contains("](https://evil.test)"), "{link}");
        assert_eq!(decoded_link_destination(&link), malicious);

        for target in [
            "https://good.test/path_(x)",
            "https://good.test/a)b",
            "https://good.test/a[b]c",
            "https://good.test/a`b?x={y}|z",
        ] {
            let link = markdown_link("label", target);
            assert_eq!(decoded_link_destination(&link), target, "{link}");
        }
    }
}
