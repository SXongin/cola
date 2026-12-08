//! The doc-link guard: `cargo xtask check-doc-links`.
//!
//! The live docs cite three kinds of machine-resolvable target — an `ADR-NNNN`,
//! a `docs/research/…`, `docs/reference/…` or `docs/agents/…` path (optionally
//! with an in-page `#anchor`), and an `src/…:line` pin — and a dead one is
//! invisible to review until a reader follows it. This guard resolves every
//! citation and fails with the citing file and line.
//!
//! A pin is checked for existence and range only: the file must exist and the
//! cited lines must be within it. Drift by ±lines after an unrelated edit is
//! expected and is not a finding (ADR-0110); matching the statement at the line
//! would turn every reformat into a doc edit.
//!
//! A fourth kind is the pitfall citation: `AGENTS.md`'s "Known pitfalls" list
//! gives each trap a slug, and every other document cites *pitfall* + that slug
//! (ADR-0084). A position (`pitfall #13`) or a slug the list does not carry is
//! the same kind of dead reference, so it fails here — the slug set is read from
//! the index itself, and the scanned surface includes `src/` doc comments.
//!
//! `docs/research/` is dated evidence about the tree at the commit it records.
//! Its `ADR-NNNN` and doc-path citations are still checked — those name things
//! that outlive the commit — but its `src/…:line` pins are not: the files they
//! name have since moved or been deleted by ordinary refactoring, and rewriting
//! the pins would falsify the record. It remains a valid link target when a live
//! doc cites it.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::exit;

/// Root documents scanned in addition to everything under `docs/`.
pub(crate) const ROOT_DOCS: &[&str] = &[
    "AGENTS.md",
    "GLOSSARY.md",
    "CONTRIBUTING.md",
    "CODING_STANDARDS.md",
];

/// Dated research records keep their source pins as written (see the module
/// doc); their ADR and doc-path citations are still checked.
pub(crate) const HISTORICAL_PINS_PREFIX: &str = "docs/research/";

/// An ADR carrying this many amendment banners is a mandatory read at review
/// (ADR-0110 §3); the count is a warning, never a failure.
pub(crate) const BANNER_THRESHOLD: usize = 3;

/// The banner verbs whose `by ADR-NNNN` form ADR-0110 counts.
const BANNER_VERBS: &[&str] = &["Amended", "Superseded", "Retired", "Reopened", "Ratified"];

/// The document whose "Known pitfalls" bullets define the slug set (ADR-0084).
pub(crate) const PITFALL_DOC: &str = "AGENTS.md";

/// The heading carrying those bullets — `## Known pitfalls (…)` at the time of
/// writing; the next `## ` heading closes it.
const PITFALL_SECTION: &str = "## Known pitfalls";

/// The markers a pitfall citation follows.
const PITFALL_MARKERS: &[&str] = &["pitfall", "AGENTS.md", "已知坑"];

/// The one scanned record that may spell the old positions out: ADR-0084 states
/// the map, and the frozen `.scratch/` archive — also pre-slug by policy — is
/// outside this guard's surface.
const PITFALL_REF_EXEMPT: &[&str] = &["docs/adr/0084-pitfall-slugs.md"];

/// One machine-resolvable citation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Target {
    /// A four-digit ADR number, resolved against `docs/adr/`.
    Adr(String),
    /// A `docs/research/…`, `docs/reference/…` or `docs/agents/…` path, with an
    /// optional in-page anchor.
    DocPath { path: String, anchor: Option<String> },
    /// An `src/…:start-end` pin (`end` equals `start` for a single line).
    SourcePin { path: String, start: usize, end: usize },
    /// A pin that cannot name a source: an `usize` overflow or a path that
    /// climbs out of `src/`. Carried as written so the finding quotes it.
    InvalidPin { text: String, reason: &'static str },
    /// A doc path that climbs out of `docs/` with a `.`/`..` component.
    InvalidPath { text: String },
}

impl Target {
    fn text(&self) -> String {
        match self {
            Self::Adr(number) => format!("ADR-{number}"),
            Self::DocPath {
                path,
                anchor: Some(anchor),
            } => format!("{path}#{anchor}"),
            Self::DocPath { path, anchor: None } => path.clone(),
            Self::SourcePin { path, start, end } if end == start => format!("{path}:{start}"),
            Self::SourcePin { path, start, end } => format!("{path}:{start}-{end}"),
            Self::InvalidPin { text, .. } | Self::InvalidPath { text } => text.clone(),
        }
    }

    fn is_source_pin(&self) -> bool {
        matches!(self, Self::SourcePin { .. } | Self::InvalidPin { .. })
    }
}

/// One dangling citation: where it was written, what it names, and why it fails.
#[derive(Debug)]
pub(crate) struct Finding {
    pub(crate) path: String,
    pub(crate) line: usize,
    target: String,
    reason: String,
}

impl std::fmt::Display for Finding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}:{}: dangling {} — {}",
            self.path, self.line, self.target, self.reason
        )
    }
}

/// A scanned document, keyed by its repository-relative path.
#[derive(Debug)]
struct SourceDoc {
    path: String,
    content: String,
}

/// What one full scan found: the failures, the review warnings, and how many
/// citations were checked (so a test can prove the scan was not vacuous).
#[derive(Debug, Default)]
pub(crate) struct Report {
    pub(crate) findings: Vec<Finding>,
    pub(crate) warnings: Vec<String>,
    pub(crate) checked: usize,
    /// How many pitfall citations were resolved, so a test can prove the pitfall
    /// pass ran: the doc targets alone clear [`Report::checked`]'s floor.
    pub(crate) pitfall_refs: usize,
}

/// Extract every citation in `content`, one entry per line, deduplicated within
/// a line so a sentence naming the same target twice is reported once.
pub(crate) fn targets(content: &str) -> Vec<(usize, Target)> {
    let mut found = Vec::new();
    for (index, line) in content.lines().enumerate() {
        let mut targets = Vec::new();
        adr_targets(line, &mut targets);
        doc_path_targets(line, &mut targets);
        source_pin_targets(line, &mut targets);
        targets.sort();
        targets.dedup();
        found.extend(targets.into_iter().map(|target| (index + 1, target)));
    }
    found
}

/// `ADR-NNNN` citations, including the slash-separated shorthand the docs use
/// (`ADR-0105/0106/0107` cites three ADRs).
fn adr_targets(line: &str, out: &mut Vec<Target>) {
    for (start, _) in line.match_indices("ADR-") {
        if start > 0 && is_preceding_path_char(previous_char(line, start)) {
            continue;
        }
        let rest = &line[start + 4..];
        let mut offset = 0;
        loop {
            let candidate = &rest[offset..];
            let digits: String = candidate.chars().take_while(char::is_ascii_digit).collect();
            // `ADR-00012` is not a four-digit citation.
            if digits.len() != 4 || candidate[4..].starts_with(|c: char| c.is_ascii_digit()) {
                break;
            }
            out.push(Target::Adr(digits));
            offset += 4;
            // `ADR-0105/0106` continues after the slash; anything else ends the run.
            let Some(next) = rest[offset..].strip_prefix('/') else {
                break;
            };
            if !next.starts_with(|c: char| c.is_ascii_digit()) {
                break;
            }
            offset += 1;
        }
    }
}

/// `docs/research/…`, `docs/reference/…` and `docs/agents/…` paths.
fn doc_path_targets(line: &str, out: &mut Vec<Target>) {
    for prefix in ["docs/research/", "docs/reference/", "docs/agents/"] {
        for (start, _) in line.match_indices(prefix) {
            if start > 0 && is_preceding_path_char(previous_char(line, start)) {
                continue;
            }
            let (path, anchor) = doc_path_token(&line[start..]);
            if path.len() <= prefix.len() {
                continue;
            }
            if has_traversal(&path) {
                out.push(Target::InvalidPath { text: path });
            } else {
                out.push(Target::DocPath { path, anchor });
            }
        }
    }
}

/// The cited doc path and its optional `#anchor`: the whitespace-delimited token
/// with the sentence punctuation a citation can butt against removed.
///
/// Inside the token every character is allowed — `!`, `*` and a combining mark
/// are legal name characters, and an allow-list that excludes them hid real
/// files. Only the token's end is decided here; whether it exists is the
/// caller's check, so a missing `api.md!.bak` is reported rather than resolved
/// to an existing `api.md`. The anchor is trimmed the same way, so
/// `api.md#section,` cites `section`.
fn doc_path_token(rest: &str) -> (String, Option<String>) {
    let run_len = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let raw = &rest[..run_len];
    // A placeholder path — `docs/agents/upstream/<id>.md`, `…#<slug>` — carries
    // a `<…>` and names no file, so it is skipped. An angle-bracket destination
    // is not a placeholder: only its trailing `>` survives into the run and is
    // trimmed, so `[x](<docs/agents/gone.md>)` is still checked.
    if raw.contains('<') {
        return (String::new(), None);
    }
    let end = raw.find([']', '`', '|']).unwrap_or(raw.len());
    let token = trim_token_end(&raw[..end]);
    match token.split_once('#') {
        Some((path, anchor)) => {
            let anchor = trim_token_end(anchor);
            (path.to_string(), (!anchor.is_empty()).then(|| anchor.to_string()))
        }
        None => (token.to_string(), None),
    }
}

fn trim_token_end(token: &str) -> &str {
    token.trim_end_matches([
        '.', ',', ';', ':', ')', ']', '>', '"', '\'', '`', '…', '。', '，', '、', '；', '：', '）', '」',
        '』', '】', '》', '”', '’',
    ])
}

/// `src/…:line` and `src/…:start-end` pins. A bare `src/…` path is not a pin.
fn source_pin_targets(line: &str, out: &mut Vec<Target>) {
    for (start, _) in line.match_indices("src/") {
        if start > 0 && is_preceding_path_char(previous_char(line, start)) {
            continue;
        }
        let rest = &line[start..];
        let run_len = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let run = &rest[..run_len];
        // `:` anchors the pin, so the path is everything before the first
        // colon followed by a digit — legal name characters such as `!` stay in
        // it without a character allow-list deciding where it ends.
        let Some(colon) = run
            .char_indices()
            .find(|(index, c)| *c == ':' && run[index + 1..].starts_with(|d: char| d.is_ascii_digit()))
            .map(|(index, _)| index)
        else {
            continue;
        };
        let path = &run[..colon];
        if path == "src/" {
            continue;
        }
        let after = &run[colon + 1..];
        let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
        if digits.is_empty() {
            // `src/x.rs:` with no number is not a pin.
            continue;
        }
        let Ok(start_line) = digits.parse::<usize>() else {
            out.push(Target::InvalidPin {
                text: format!("{path}:{digits}"),
                reason: "invalid line number",
            });
            continue;
        };
        let mut end_line = start_line;
        let tail = &after[digits.len()..];
        if let Some(rest) = tail.strip_prefix('-') {
            let end_digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            // `src/x.rs:12-` is not a range; the single-line pin still is.
            if !end_digits.is_empty() {
                match end_digits.parse::<usize>() {
                    Ok(range_end) => end_line = range_end,
                    Err(_) => {
                        out.push(Target::InvalidPin {
                            text: format!("{path}:{digits}-{end_digits}"),
                            reason: "invalid line number",
                        });
                        continue;
                    }
                }
            }
        }
        if has_traversal(path) {
            let text = if end_line == start_line {
                format!("{path}:{start_line}")
            } else {
                format!("{path}:{start_line}-{end_line}")
            };
            out.push(Target::InvalidPin {
                text,
                reason: "path escapes src/",
            });
            continue;
        }
        out.push(Target::SourcePin {
            path: path.to_string(),
            start: start_line,
            end: end_line,
        });
    }
}

fn previous_char(line: &str, index: usize) -> char {
    line[..index].chars().next_back().unwrap_or(' ')
}

/// Characters that, immediately before `src/`, `docs/…` or `ADR-`, mean the
/// token is part of a longer path or word. Deliberately ASCII-only: Chinese
/// prose has no spaces, so `见ADR-0042` must still be a citation.
fn is_preceding_path_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '.' | '-')
}

/// A `.` or `..` component climbs out of the tree the citation claims to name.
/// Both separators count: Windows treats `\` as a separator too, so
/// `src/..\outside.md:1` is the same escape as `src/../outside.md:1`.
fn has_traversal(path: &str) -> bool {
    path.split(['/', '\\'])
        .any(|component| component == "." || component == "..")
}

/// The GitHub-style anchors of a Markdown document's ATX headings, so a
/// `path#anchor` citation can be resolved. Only the form the docs use is
/// modelled: lowercase text, whitespace to hyphens, everything but letters,
/// digits, `-` and `_` dropped (inline backticks included), and a repeated
/// heading suffixed `-1`, `-2`, … as GitHub does. A fence opens only at up to
/// three spaces, closes on the same marker character at least as long, and
/// hides every heading between; four-space-indented code is not a fence.
fn document_anchors(content: &str) -> BTreeSet<String> {
    let mut anchors = BTreeSet::new();
    let mut fence: Option<(char, usize)> = None;
    for line in content.lines() {
        let indent = line.len() - line.trim_start_matches(' ').len();
        let trimmed = line.trim_start_matches(' ');
        let marker = (indent <= 3).then(|| fence_run(trimmed)).flatten();
        if let Some((open_char, open_len)) = fence {
            if let Some((close_char, close_len)) = marker
                && close_char == open_char
                && close_len >= open_len
                && trimmed[close_len..].trim().is_empty()
            {
                fence = None;
            }
            continue;
        }
        if let Some(marker) = marker {
            fence = Some(marker);
        } else if let Some(base) = heading_anchor(line) {
            insert_anchor(&base, &mut anchors);
        }
    }
    anchors
}

/// GitHub's duplicate-heading suffix: the first `setup` stays `setup`, the next
/// becomes `setup-1`, and a candidate already taken (a literal `setup-1`) is
/// skipped.
fn insert_anchor(base: &str, anchors: &mut BTreeSet<String>) {
    if anchors.insert(base.to_string()) {
        return;
    }
    let mut suffix = 1;
    loop {
        if anchors.insert(format!("{base}-{suffix}")) {
            return;
        }
        suffix += 1;
    }
}

/// The marker run of a code fence: three or more of the same backtick or tilde.
fn fence_run(line: &str) -> Option<(char, usize)> {
    let marker = line.chars().next()?;
    if marker != '`' && marker != '~' {
        return None;
    }
    let len = line.chars().take_while(|c| *c == marker).count();
    (len >= 3).then_some((marker, len))
}

fn heading_anchor(line: &str) -> Option<String> {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let level = trimmed.chars().take_while(|c| *c == '#').count();
    if level == 0 || level > 6 {
        return None;
    }
    let rest = &trimmed[level..];
    let text = rest.strip_prefix(' ')?;
    if text.trim().is_empty() {
        return None;
    }
    let mut slug = String::new();
    for c in text.trim().to_lowercase().chars() {
        if c.is_alphanumeric() || c == '-' || c == '_' {
            slug.push(c);
        } else if c.is_whitespace() {
            slug.push('-');
        }
    }
    Some(slug)
}

/// Count the `Amended/Superseded/Retired/Reopened/Ratified by ADR-NNNN` banners
/// in one ADR. A dated amendment ("Amended 2026-10-01 (#470)") is a banner too
/// in the review sense, but it is not the `by ADR` form ADR-0110 counts.
pub(crate) fn banner_count(content: &str) -> usize {
    content
        .lines()
        .filter(|line| {
            let line = line.trim_start();
            let Some(rest) = line.strip_prefix("> **") else {
                return false;
            };
            let Some(end) = rest.find("**") else {
                return false;
            };
            let label = &rest[..end];
            if !BANNER_VERBS.iter().any(|verb| label.starts_with(verb)) {
                return false;
            }
            // `by ADR-NNNN` must carry a four-digit number; a malformed label is
            // not the banner form ADR-0110 counts.
            label.split_once("by ADR-").is_some_and(|(_, tail)| {
                // `str::get` refuses a slice that is not a char boundary, so a
                // malformed Unicode label is a non-banner, not a panic. The
                // fifth character must not be a digit: `ADR-00012` is not
                // `ADR-NNNN`.
                tail.get(..4)
                    .is_some_and(|prefix| prefix.bytes().all(|byte| byte.is_ascii_digit()))
                    && !tail
                        .get(4..)
                        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
            })
        })
        .count()
}

/// Every ADR file's four-digit number and its repository-relative path.
fn read_adrs(root: &Path) -> Result<BTreeMap<String, String>, String> {
    let dir = root.join("docs/adr");
    let entries = std::fs::read_dir(&dir).map_err(|e| {
        format!(
            "error: cannot scan doc-links ADR directory {}: {e}",
            dir.display()
        )
    })?;
    let mut adrs = BTreeMap::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("error: cannot read an entry of {}: {e}", dir.display()))?;
        if !entry.path().is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let bytes = name.as_bytes();
        if bytes.len() < 6
            || !name.ends_with(".md")
            || !bytes[..4].iter().all(u8::is_ascii_digit)
            || bytes[4] != b'-'
        {
            continue;
        }
        // The first four bytes are ASCII digits, so the slice is a char boundary.
        let number = &name[..4];
        if let Some(previous) = adrs.insert(number.to_string(), format!("docs/adr/{name}")) {
            return Err(format!(
                "error: ADR number {number} is claimed by both {previous} and {name}"
            ));
        }
    }
    if adrs.is_empty() {
        return Err(format!("error: no numbered ADRs found under {}", dir.display()));
    }
    Ok(adrs)
}

/// Every Markdown document the guard reads, sorted by path. `docs/research/` is
/// skipped as a source; the root documents are always read.
fn scan_sources(root: &Path) -> Result<Vec<SourceDoc>, String> {
    let docs = root.join("docs");
    let docs_root = docs.canonicalize().map_err(|e| {
        format!(
            "error: cannot resolve doc-links directory {}: {e}",
            docs.display()
        )
    })?;
    let mut paths = Vec::new();
    collect_markdown(&docs, &docs_root, &mut paths, &mut BTreeSet::new())?;
    for relative in ROOT_DOCS {
        let path = root.join(relative);
        if !path.is_file() {
            return Err(format!("error: doc-links scan target {relative} does not exist"));
        }
        paths.push(path);
    }
    paths.sort();

    paths
        .into_iter()
        .map(|path| {
            let content = std::fs::read_to_string(&path)
                .map_err(|e| format!("error: cannot read doc-links candidate {}: {e}", path.display()))?;
            Ok(SourceDoc {
                path: relative_path(root, &path),
                content,
            })
        })
        .collect()
}

fn collect_markdown(
    dir: &Path,
    docs_root: &Path,
    paths: &mut Vec<PathBuf>,
    visited: &mut BTreeSet<PathBuf>,
) -> Result<(), String> {
    // Canonicalising before the visited check keeps a directory symlink (the
    // repo has none under `docs/`, but a future one must not loop) from
    // walking the same tree through ever-longer paths. The same canonical path
    // keeps a link that escapes the checkout out of the scan.
    let canonical = dir
        .canonicalize()
        .map_err(|e| format!("error: cannot resolve doc-links directory {}: {e}", dir.display()))?;
    if !canonical.starts_with(docs_root) || !visited.insert(canonical) {
        return Ok(());
    }
    let entries = std::fs::read_dir(dir)
        .map_err(|e| format!("error: cannot scan doc-links directory {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("error: cannot read an entry of {}: {e}", dir.display()))?;
        let path = entry.path();
        // A broken or out-of-tree link is not part of the docs tree.
        let Ok(target) = path.canonicalize() else {
            continue;
        };
        if !target.starts_with(docs_root) {
            continue;
        }
        if target.is_dir() {
            collect_markdown(&path, docs_root, paths, visited)?;
        } else if path.extension().is_some_and(|ext| ext == "md") {
            paths.push(path);
        }
    }
    Ok(())
}

fn relative_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// The dangling citations in one document, from its already-extracted targets.
fn dangling(
    root: &Path,
    adrs: &BTreeMap<String, String>,
    path: &str,
    targets: &[(usize, Target)],
) -> Vec<Finding> {
    let mut findings = Vec::new();
    let mut line_counts: BTreeMap<String, Option<usize>> = BTreeMap::new();
    let mut headings: BTreeMap<String, Option<BTreeSet<String>>> = BTreeMap::new();
    for (line, target) in targets {
        let reason = match target {
            Target::InvalidPin { reason, .. } => Some(reason.to_string()),
            Target::InvalidPath { .. } => Some("path escapes docs/".to_string()),
            Target::Adr(number) if !adrs.contains_key(number) => Some("no such ADR".to_string()),
            Target::Adr(_) => None,
            Target::DocPath { path, anchor } => {
                let file = root.join(path);
                if !file.is_file() {
                    Some("no such file".to_string())
                } else if let Some(anchor) = anchor {
                    let anchors = headings.entry(path.clone()).or_insert_with(|| {
                        std::fs::read_to_string(&file)
                            .ok()
                            .map(|content| document_anchors(&content))
                    });
                    match anchors {
                        Some(anchors) if anchors.contains(anchor) => None,
                        Some(_) => Some(format!("no such heading anchor in {path}")),
                        None => Some("no such file".to_string()),
                    }
                } else {
                    None
                }
            }
            Target::SourcePin { path, start, end } => {
                let lines = *line_counts.entry(path.clone()).or_insert_with(|| {
                    std::fs::read_to_string(root.join(path))
                        .ok()
                        .map(|content| content.lines().count())
                });
                match lines {
                    None => Some("no such source file".to_string()),
                    Some(_) if *start == 0 || *end < *start => Some("invalid line range".to_string()),
                    Some(count) if *start > count || *end > count => {
                        Some(format!("the source file has {count} lines"))
                    }
                    Some(_) => None,
                }
            }
        };
        if let Some(reason) = reason {
            findings.push(Finding {
                path: path.to_string(),
                line: *line,
                target: target.text(),
                reason,
            });
        }
    }
    findings
}

/// Warnings for every ADR carrying an amendment count at or above the threshold.
fn banner_warnings(root: &Path, adrs: &BTreeMap<String, String>) -> Result<Vec<String>, String> {
    let mut warnings = Vec::new();
    for adr in adrs.values() {
        let content = std::fs::read_to_string(root.join(adr))
            .map_err(|e| format!("error: cannot read doc-links ADR {adr}: {e}"))?;
        let count = banner_count(&content);
        if count >= BANNER_THRESHOLD {
            warnings.push(format!(
                "warning: {adr}: {count} amendment banners — a mandatory read at review (ADR-0110 §3)"
            ));
        }
    }
    Ok(warnings)
}

/// The pitfall slugs, read from `AGENTS.md`'s bullets so the index stays the one
/// authority and no second list can drift out of step with it.
fn pitfall_slugs(root: &Path) -> Result<BTreeSet<String>, String> {
    let path = root.join(PITFALL_DOC);
    let content = std::fs::read_to_string(&path).map_err(|e| {
        format!(
            "error: cannot read doc-links pitfall index {}: {e}",
            path.display()
        )
    })?;
    let slugs = parse_slugs(&content);
    if slugs.is_empty() {
        return Err(format!(
            "error: no `{PITFALL_SECTION}` bullet in {} names a slug",
            path.display()
        ));
    }
    Ok(slugs)
}

/// The slugs of one "Known pitfalls" section, and nothing from the lists around
/// it.
fn parse_slugs(content: &str) -> BTreeSet<String> {
    let mut slugs = BTreeSet::new();
    let mut inside = false;
    for line in content.lines() {
        if line.starts_with("## ") {
            inside = line.trim_end().starts_with(PITFALL_SECTION);
            continue;
        }
        if !inside {
            continue;
        }
        let Some(rest) = line.strip_prefix("- **`") else {
            continue;
        };
        if let Some((slug, _)) = rest.split_once("`**") {
            slugs.insert(slug.to_string());
        }
    }
    slugs
}

/// One candidate the scanner found after a citation marker.
#[derive(Debug, PartialEq, Eq)]
struct Citation {
    /// The marker it followed, so a finding can quote the citation as written.
    marker: &'static str,
    token: String,
    /// A position (`#13`, `15`), which is never a slug.
    numeric: bool,
    /// Backticked, which marks the word as a citation whatever its shape.
    marked: bool,
}

impl Citation {
    fn text(&self) -> String {
        format!("{} {}", self.marker, self.token)
    }

    /// Whether the token is meant as a citation: a position, a marked-up word, a
    /// hyphenated slug, or a slug the index carries.
    fn is_citation(&self, slugs: &BTreeSet<String>) -> bool {
        self.numeric || self.marked || self.token.contains('-') || slugs.contains(&self.token)
    }
}

/// The citation candidates on one line.
///
/// A marker is a word of its own (`pitfalls` and `pitfall-slugs` are not), and
/// its token follows after spaces and markup, so `*pitfall attach*`,
/// `pitfall `card-repaints``, `AGENTS.md #13` and `已知坑 #12` all resolve here.
///
/// A bare word after `pitfall` is **prose**, not a citation: "This pitfall is
/// easy to miss" must not fail, and an English word and a single-word slug have
/// the same shape, so nothing but the index tells them apart. A citation
/// therefore marks itself — backticked (the ADR-0084 form), hyphenated, or a
/// slug the index carries. The blind spot that leaves is an unmarked,
/// unindexed **single-word** slug; a renamed multi-word slug does not hide,
/// because a hyphen is a strong enough signal to check it.
fn citations(line: &str) -> Vec<Citation> {
    let mut found = Vec::new();
    for marker in PITFALL_MARKERS {
        for (start, _) in line.match_indices(marker) {
            // ASCII only: a CJK sentence runs straight into the marker
            // (`请参见已知坑 #12`), and those characters are alphanumeric.
            if line[..start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric())
            {
                continue;
            }
            let rest = &line[start + marker.len()..];
            let mut chars = rest.char_indices();
            match chars.next() {
                Some((_, first)) if first.is_whitespace() => {}
                _ => continue,
            }
            let mut marked = false;
            let mut token_start = rest.len();
            for (offset, ch) in chars {
                match ch {
                    ' ' | '\t' | '`' | '*' | '_' | '(' | '"' => marked |= ch == '`',
                    c if c.is_ascii_alphanumeric() || c == '#' || c == '-' => {
                        token_start = offset;
                        break;
                    }
                    _ => break,
                }
            }
            let token: String = rest[token_start..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '#' || *c == '-')
                .collect();
            let digits = token.trim_start_matches('#');
            let numeric = !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit());
            // `AGENTS.md` is also prose ("edited AGENTS.md (1 replacement)"): only
            // its `AGENTS.md #N` form is a citation.
            if *marker != "pitfall" && !token.starts_with('#') {
                continue;
            }
            if !token.is_empty() {
                found.push(Citation {
                    marker,
                    token,
                    numeric,
                    marked,
                });
            }
        }
    }
    found
}

/// The pitfall citations in one document that do not resolve, and how many were
/// checked. ADR-0084 is exempt: it must be able to spell the old positions out.
fn pitfall_findings(path: &str, content: &str, slugs: &BTreeSet<String>) -> (Vec<Finding>, usize) {
    if PITFALL_REF_EXEMPT.contains(&path) {
        return (Vec::new(), 0);
    }
    let mut findings = Vec::new();
    let mut checked = 0;
    for (index, line) in content.lines().enumerate() {
        let mut seen = BTreeSet::new();
        for citation in citations(line) {
            if !citation.is_citation(slugs) {
                continue;
            }
            let target = citation.text();
            if !seen.insert(target.clone()) {
                continue;
            }
            checked += 1;
            if !citation.numeric && slugs.contains(&citation.token) {
                continue;
            }
            let reason = if citation.numeric {
                "a pitfall is cited by its slug, not by position (ADR-0084)"
            } else {
                "no such slug in AGENTS.md's Known pitfalls"
            };
            findings.push(Finding {
                path: path.to_string(),
                line: index + 1,
                target,
                reason: reason.to_string(),
            });
        }
    }
    (findings, checked)
}

/// Run the whole guard: fail on any dangling citation, warn on the banner count.
pub(crate) fn check_tree(root: &Path) -> Result<Report, String> {
    let adrs = read_adrs(root)?;
    let slugs = pitfall_slugs(root)?;
    let sources = scan_sources(root)?;
    let code = crate::source_scan::read_sources(&root.join("src"), "doc-links")?;
    let mut report = Report {
        warnings: banner_warnings(root, &adrs)?,
        ..Report::default()
    };
    for source in &sources {
        let historical = source.path.starts_with(HISTORICAL_PINS_PREFIX);
        let targets: Vec<(usize, Target)> = targets(&source.content)
            .into_iter()
            .filter(|(_, target)| !(historical && target.is_source_pin()))
            .collect();
        report.checked += targets.len();
        report
            .findings
            .extend(dangling(root, &adrs, &source.path, &targets));
        let (findings, checked) = pitfall_findings(&source.path, &source.content, &slugs);
        report.findings.extend(findings);
        report.pitfall_refs += checked;
    }
    for source in &code {
        let (findings, checked) = pitfall_findings(&source.path, &source.content, &slugs);
        report.findings.extend(findings);
        report.pitfall_refs += checked;
    }
    Ok(report)
}

/// `cargo xtask check-doc-links`: fail on a dangling doc citation, or when the
/// tree cannot be scanned. Banner counts are printed as warnings only.
pub(crate) fn run() {
    exit(run_on(&crate::repo_root()));
}

/// The command body and its exit status, without the process exit: a dangling
/// citation is a failure, a banner warning is not.
fn run_on(root: &Path) -> i32 {
    run_with(root, &mut std::io::stderr())
}

/// [`run_on`] writing to `out`, so the tests can assert what the command prints.
fn run_with(root: &Path, out: &mut impl Write) -> i32 {
    let report = match check_tree(root) {
        Ok(report) => report,
        Err(error) => {
            let _ = writeln!(out, "{error}");
            return 1;
        }
    };
    for warning in &report.warnings {
        let _ = writeln!(out, "{warning}");
    }
    if report.findings.is_empty() {
        return 0;
    }
    for finding in &report.findings {
        let _ = writeln!(out, "{finding}");
    }
    let _ = writeln!(
        out,
        "{} citation(s) failed — a dangling doc link or a pitfall not cited by \
         slug; fix the reference or delete it; re-run `cargo xtask check-doc-links`",
        report.findings.len()
    );
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The detail file the `AGENTS.md` one-liners link to. Its `## <slug>`
    /// headings are the anchors, so its section set must equal the slug set.
    const PITFALL_DETAIL_DOC: &str = "docs/agents/pitfalls.md";

    /// Extract one line; resolution against the tree is exercised through
    /// [`Tree`].
    fn extract(line: &str) -> Vec<(usize, Target)> {
        targets(line)
    }

    /// A throwaway repository tree; each test gets its own directory.
    struct Tree {
        root: PathBuf,
    }

    impl Tree {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!("cola-doc-links-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("docs/adr")).expect("create the test tree");
            for doc in ROOT_DOCS {
                std::fs::write(root.join(doc), "# doc\n").expect("write a root document");
            }
            std::fs::write(
                root.join(PITFALL_DOC),
                "# AGENTS\n\n## Known pitfalls\n\n- **`attach`** — one store, many clients.\n\n\
                 ## Next\n\n- **`not-a-pitfall`** — outside the section.\n",
            )
            .expect("write the pitfall index");
            std::fs::create_dir_all(root.join("src")).expect("create the source tree");
            std::fs::write(root.join("docs/adr/0001-baseline.md"), "# baseline\n")
                .expect("write the baseline ADR");
            Self { root }
        }

        fn file(&self, relative: &str, content: &str) {
            let path = self.root.join(relative);
            std::fs::create_dir_all(path.parent().expect("a file has a parent"))
                .expect("create the parent directory");
            std::fs::write(path, content).expect("write the file");
        }

        fn dir(&self, relative: &str) {
            std::fs::create_dir_all(self.root.join(relative)).expect("create the directory");
        }

        fn check(&self) -> Report {
            check_tree(&self.root).expect("the test tree must scan")
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn every_citation_kind_is_extracted() {
        let line = "See ADR-0042, `docs/research/x/y.md`, and `src/bridge/core.rs:47-52`.";
        let targets: Vec<Target> = extract(line).into_iter().map(|(_, t)| t).collect();
        assert_eq!(
            targets,
            vec![
                Target::Adr("0042".to_string()),
                Target::DocPath {
                    path: "docs/research/x/y.md".to_string(),
                    anchor: None,
                },
                Target::SourcePin {
                    path: "src/bridge/core.rs".to_string(),
                    start: 47,
                    end: 52
                },
            ]
        );
    }

    #[test]
    fn markdown_punctuation_and_anchors_are_not_part_of_a_path() {
        let line = "see docs/reference/api.md#section, and docs/research/a/b.md).";
        let targets: Vec<Target> = extract(line).into_iter().map(|(_, target)| target).collect();
        assert_eq!(
            targets,
            vec![
                Target::DocPath {
                    path: "docs/reference/api.md".to_string(),
                    anchor: Some("section".to_string()),
                },
                Target::DocPath {
                    path: "docs/research/a/b.md".to_string(),
                    anchor: None,
                },
            ]
        );
    }

    #[test]
    fn a_bare_source_path_is_not_a_pin() {
        assert!(extract("`src/bridge/core.rs`").is_empty());
    }

    #[test]
    fn a_placeholder_path_is_not_a_citation() {
        let targets: Vec<Target> =
            extract("`docs/agents/upstream/<id>.md`, `docs/agents/pitfalls.md#<slug>`")
                .into_iter()
                .map(|(_, target)| target)
                .collect();
        assert!(targets.is_empty(), "{targets:?}");
    }

    #[test]
    fn an_angle_bracket_destination_is_still_checked() {
        let tree = Tree::new("angle-destination");
        tree.file("docs/note.md", "see [detail](<docs/agents/gone.md#target>)\n");
        let findings = tree.check().findings;
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert!(
            findings[0].to_string().contains("docs/agents/gone.md#target"),
            "{}",
            findings[0]
        );
    }

    #[test]
    fn a_shorthand_adr_list_resolves_every_number() {
        let targets: Vec<Target> = extract("ADR-0105/0106/0107")
            .into_iter()
            .map(|(_, target)| target)
            .collect();
        assert_eq!(
            targets,
            vec![
                Target::Adr("0105".to_string()),
                Target::Adr("0106".to_string()),
                Target::Adr("0107".to_string()),
            ]
        );
    }

    #[test]
    fn a_five_digit_number_is_not_an_adr_citation() {
        assert!(extract("ADR-00012").is_empty());
    }

    #[test]
    fn a_host_repository_path_is_not_a_cola_pin() {
        assert!(extract("packages/core/src/session.ts:75-82").is_empty());
    }

    #[test]
    fn a_degenerate_src_prefix_is_not_a_pin() {
        assert!(extract("`src/:12`").is_empty());
    }

    #[test]
    fn a_non_adr_continuation_ends_the_shorthand_run() {
        for line in ["ADR-0105/x", "ADR-0105/01062"] {
            let targets: Vec<Target> = extract(line).into_iter().map(|(_, target)| target).collect();
            assert_eq!(targets, vec![Target::Adr("0105".to_string())], "{line}");
        }
    }

    #[test]
    fn a_trailing_hyphen_without_a_range_end_is_a_single_line_pin() {
        let targets: Vec<Target> = extract("`src/a.rs:12-`")
            .into_iter()
            .map(|(_, target)| target)
            .collect();
        assert_eq!(
            targets,
            vec![Target::SourcePin {
                path: "src/a.rs".to_string(),
                start: 12,
                end: 12,
            }]
        );
    }

    #[test]
    fn an_existing_reference_resolves() {
        let tree = Tree::new("resolves");
        tree.file("docs/research/a/b.md", "# b\n");
        tree.file("src/bridge/core.rs", "one\ntwo\nthree\n");
        tree.file(
            "docs/adr/0002-ok.md",
            "ADR-0001, `docs/research/a/b.md`, `src/bridge/core.rs:2-3`.\n",
        );
        assert_eq!(tree.check().findings.len(), 0);
        assert!(tree.check().checked > 0, "the scan must not be vacuous");
    }

    #[test]
    fn a_missing_adr_fails_naming_the_citing_line() {
        let tree = Tree::new("missing-adr");
        tree.file("docs/adr/0002-note.md", "intro\nSee ADR-9999.\n");
        let findings = tree.check().findings;
        assert_eq!(findings.len(), 1, "{findings:?}");
        let finding = findings[0].to_string();
        assert!(finding.contains("docs/adr/0002-note.md:2"), "{finding}");
        assert!(finding.contains("ADR-9999"), "{finding}");
    }

    #[test]
    fn a_missing_reference_path_fails() {
        let tree = Tree::new("missing-path");
        tree.file("docs/note.md", "see `docs/research/gone.md`\n");
        let findings = tree.check().findings;
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert!(
            findings[0].to_string().contains("docs/research/gone.md"),
            "{}",
            findings[0]
        );
    }

    #[test]
    fn an_existing_anchor_resolves() {
        let tree = Tree::new("anchor-resolves");
        tree.file("docs/agents/note.md", "# Note\n\n## attach\n\ntext\n");
        tree.file("docs/note.md", "see `docs/agents/note.md#attach`\n");
        assert!(tree.check().findings.is_empty(), "{:?}", tree.check().findings);
    }

    #[test]
    fn a_missing_anchor_fails() {
        let tree = Tree::new("anchor-missing");
        tree.file("docs/agents/note.md", "# Note\n\n## attach\n\ntext\n");
        tree.file("docs/note.md", "see `docs/agents/note.md#attachh`\n");
        let findings = tree.check().findings;
        assert_eq!(findings.len(), 1, "{findings:?}");
        let finding = findings[0].to_string();
        assert!(finding.contains("docs/agents/note.md#attachh"), "{finding}");
        assert!(finding.contains("no such heading anchor"), "{finding}");
    }

    #[test]
    fn an_indented_code_heading_is_not_an_anchor() {
        let tree = Tree::new("indented-heading");
        tree.file("docs/agents/note.md", "# Note\n\n    ## removed\n");
        tree.file("docs/note.md", "see `docs/agents/note.md#removed`\n");
        let findings = tree.check().findings;
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert!(
            findings[0].to_string().contains("no such heading anchor"),
            "{}",
            findings[0]
        );
    }

    #[test]
    fn a_duplicate_heading_anchor_resolves() {
        let tree = Tree::new("duplicate-heading");
        tree.file("docs/agents/note.md", "# Note\n\n## Setup\n\n## Setup\n");
        tree.file("docs/note.md", "see `docs/agents/note.md#setup-1`\n");
        assert!(tree.check().findings.is_empty(), "{:?}", tree.check().findings);
    }

    #[test]
    fn heading_anchors_drop_inline_markup_and_punctuation() {
        assert_eq!(
            heading_anchor("## card-repaints").as_deref(),
            Some("card-repaints")
        );
        assert_eq!(
            heading_anchor("### `wire-shapes`").as_deref(),
            Some("wire-shapes")
        );
        assert_eq!(
            heading_anchor("## Attach: one store").as_deref(),
            Some("attach-one-store")
        );
        assert_eq!(heading_anchor("#no-space"), None);
    }

    #[test]
    fn headings_inside_a_fence_are_not_anchors() {
        let anchors = document_anchors("# Doc\n\n```\n## not-a-heading\n```\n\n## real\n");
        assert!(anchors.contains("real"), "{anchors:?}");
        assert!(!anchors.contains("not-a-heading"), "{anchors:?}");
    }

    #[test]
    fn a_tilde_fence_ignores_backticks_inside_it() {
        let anchors = document_anchors("~~~\n```\n## fake\n```\n~~~\n## real\n");
        assert!(anchors.contains("real"), "{anchors:?}");
        assert!(!anchors.contains("fake"), "{anchors:?}");
    }

    #[test]
    fn indented_code_is_not_a_heading() {
        assert_eq!(heading_anchor("    ## removed"), None);
        assert_eq!(heading_anchor("   ## kept").as_deref(), Some("kept"));
    }

    #[test]
    fn an_indented_fence_does_not_hide_a_heading() {
        let anchors = document_anchors("    ```\n## real\n");
        assert!(anchors.contains("real"), "{anchors:?}");
    }

    #[test]
    fn duplicate_headings_get_the_github_suffix() {
        let anchors = document_anchors("## Setup\n\n## Setup\n\n## Setup\n");
        assert_eq!(
            anchors,
            BTreeSet::from(["setup".to_string(), "setup-1".to_string(), "setup-2".to_string(),])
        );
    }

    #[test]
    fn a_parenthesis_inside_a_filename_is_not_a_terminator() {
        let targets: Vec<Target> = extract("`docs/agents/foo(bar).md`")
            .into_iter()
            .map(|(_, target)| target)
            .collect();
        assert_eq!(
            targets,
            vec![Target::DocPath {
                path: "docs/agents/foo(bar).md".to_string(),
                anchor: None,
            }]
        );
    }

    /// The detail file and the index are two views of one slug set: a moved,
    /// renamed or added section must be matched in `AGENTS.md` and vice versa,
    /// and a duplicated heading must not collapse into the set.
    #[test]
    fn the_pitfalls_detail_file_has_one_section_per_slug() {
        let root = crate::repo_root();
        let slugs = pitfall_slugs(&root).expect("the repository index must parse");
        let content = std::fs::read_to_string(root.join(PITFALL_DETAIL_DOC))
            .expect("the pitfalls detail file must be readable");
        let sections: Vec<String> = content
            .lines()
            .filter_map(|line| line.strip_prefix("## "))
            .map(|heading| heading.trim().to_string())
            .collect();
        assert_eq!(
            sections.len(),
            slugs.len(),
            "each slug needs exactly one `## <slug>` section"
        );
        let unique: BTreeSet<String> = sections.into_iter().collect();
        assert_eq!(
            unique, slugs,
            "every `##` heading names a slug, and every slug has one"
        );
    }

    #[test]
    fn a_pin_to_a_missing_source_file_fails() {
        let tree = Tree::new("missing-source");
        tree.file("docs/note.md", "`src/bridge/gone.rs:1`\n");
        let findings = tree.check().findings;
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert!(
            findings[0].to_string().contains("no such source file"),
            "{}",
            findings[0]
        );
    }

    #[test]
    fn a_pin_that_fits_the_file_resolves() {
        let tree = Tree::new("pin-fits");
        tree.file("src/small.rs", "one\ntwo\nthree\n");
        tree.file("docs/note.md", "`src/small.rs:3-3`\n");
        assert_eq!(tree.check().findings.len(), 0);
    }

    #[test]
    fn a_pin_may_name_any_file_under_src() {
        let tree = Tree::new("pin-non-rs");
        tree.file("src/feishu/fixtures/card.json", "one\ntwo\n");
        tree.file("docs/note.md", "`src/feishu/fixtures/card.json:2`\n");
        assert_eq!(tree.check().findings.len(), 0);
    }

    #[test]
    fn a_line_past_the_end_fails() {
        let tree = Tree::new("pin-past-end");
        tree.file("src/small.rs", "one\ntwo\nthree\n");
        tree.file("docs/note.md", "`src/small.rs:4`\n");
        assert_eq!(tree.check().findings.len(), 1);
    }

    #[test]
    fn a_range_past_the_end_fails() {
        let tree = Tree::new("pin-range-past-end");
        tree.file("src/small.rs", "one\ntwo\nthree\n");
        tree.file("docs/note.md", "`src/small.rs:2-4`\n");
        assert_eq!(tree.check().findings.len(), 1);
    }

    #[test]
    fn an_inverted_range_fails() {
        let tree = Tree::new("pin-inverted");
        tree.file("src/small.rs", "one\ntwo\nthree\n");
        tree.file("docs/note.md", "`src/small.rs:3-2`\n");
        assert_eq!(tree.check().findings.len(), 1);
    }

    #[test]
    fn a_pin_that_climbs_out_of_src_fails() {
        let tree = Tree::new("pin-traversal");
        tree.file("docs/note.md", "`src/../CONTRIBUTING.md:1`\n");
        let findings = tree.check().findings;
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert!(
            findings[0].to_string().contains("path escapes src/"),
            "{}",
            findings[0]
        );
    }

    /// Windows treats `\` as a separator, so it is an escape too.
    #[test]
    fn a_pin_that_climbs_out_of_src_with_a_backslash_fails() {
        let tree = Tree::new("pin-traversal-backslash");
        tree.file("docs/note.md", "`src/..\\CONTRIBUTING.md:1`\n");
        let findings = tree.check().findings;
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert!(
            findings[0].to_string().contains("path escapes src/"),
            "{}",
            findings[0]
        );
    }

    #[test]
    fn a_doc_path_that_climbs_out_of_docs_fails() {
        let tree = Tree::new("path-traversal");
        tree.file("docs/note.md", "`docs/research/../../CONTRIBUTING.md`\n");
        let findings = tree.check().findings;
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert!(
            findings[0].to_string().contains("path escapes docs/"),
            "{}",
            findings[0]
        );
    }

    #[test]
    fn a_line_number_too_large_to_parse_fails() {
        let tree = Tree::new("pin-start-overflow");
        tree.file("src/small.rs", "one\n");
        tree.file("docs/note.md", "`src/small.rs:99999999999999999999999999`\n");
        let findings = tree.check().findings;
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert!(
            findings[0].to_string().contains("invalid line number"),
            "{}",
            findings[0]
        );
    }

    #[test]
    fn a_range_end_too_large_to_parse_fails() {
        let tree = Tree::new("pin-end-overflow");
        tree.file("src/small.rs", "one\n");
        tree.file("docs/note.md", "`src/small.rs:1-99999999999999999999999999`\n");
        let findings = tree.check().findings;
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert!(
            findings[0].to_string().contains("invalid line number"),
            "{}",
            findings[0]
        );
    }

    /// A directory symlink back into the scanned tree must be visited once, not
    /// followed through ever-longer paths. The property is termination: a
    /// regression hangs this test rather than failing it.
    #[cfg(unix)]
    #[test]
    fn a_directory_symlink_cycle_is_scanned_once() {
        let tree = Tree::new("symlink-cycle");
        std::os::unix::fs::symlink(tree.root.join("docs"), tree.root.join("docs/loop"))
            .expect("create the directory symlink");
        let report = tree.check();
        assert!(report.findings.is_empty(), "{:?}", report.findings);
    }

    #[test]
    fn a_citation_with_a_non_ascii_path_component_resolves() {
        let tree = Tree::new("unicode-path");
        tree.file("docs/reference/接口.md", "# api\n");
        tree.file("src/路径.rs", "one\n");
        tree.file("docs/note.md", "`docs/reference/接口.md`, `src/路径.rs:1`\n");
        assert_eq!(tree.check().findings.len(), 0);
    }

    #[test]
    fn a_missing_non_ascii_reference_fails() {
        let tree = Tree::new("unicode-missing");
        tree.file("docs/note.md", "`docs/reference/接口.md`\n");
        assert_eq!(tree.check().findings.len(), 1);
    }

    /// `!` is a legal name character, so it is inside the cited token.
    #[test]
    fn a_path_with_a_bang_resolves() {
        let tree = Tree::new("bang-path");
        tree.file("docs/reference/api!.md", "# api\n");
        tree.file("docs/note.md", "`docs/reference/api!.md`\n");
        assert_eq!(tree.check().findings.len(), 0);
    }

    #[test]
    fn a_pin_with_a_bang_resolves() {
        let tree = Tree::new("bang-pin");
        tree.file("src/thing!.rs", "one\n");
        tree.file("docs/note.md", "`src/thing!.rs:1`\n");
        assert_eq!(tree.check().findings.len(), 0);
    }

    /// A colon after a backticked path is prose, not part of the name.
    #[test]
    fn a_colon_after_a_path_is_not_part_of_it() {
        let tree = Tree::new("colon-path");
        tree.file("docs/reference/api.md", "# api\n");
        tree.file("docs/note.md", "See `docs/reference/api.md`: details follow.\n");
        assert_eq!(tree.check().findings.len(), 0);
    }

    /// A missing file whose name extends an existing one must not resolve to
    /// the shorter file: the next character is still a path continuation.
    #[test]
    fn a_missing_path_that_extends_an_existing_one_fails() {
        let tree = Tree::new("extended-path");
        tree.file("docs/reference/api.md", "# api\n");
        tree.file("docs/note.md", "`docs/reference/api.md!.bak`\n");
        assert_eq!(tree.check().findings.len(), 1);
    }

    /// A decomposed name carries a combining mark (`cafe\u{0301}.md`), which an
    /// alphanumeric allow-list would truncate and then call missing.
    #[test]
    fn a_combining_mark_in_a_path_resolves() {
        let tree = Tree::new("combining-mark");
        tree.file("docs/reference/cafe\u{0301}.md", "# api\n");
        tree.file("docs/note.md", "`docs/reference/cafe\u{0301}.md`\n");
        assert_eq!(tree.check().findings.len(), 0);
    }

    /// Chinese prose has no spaces, so a citation directly after it must still
    /// be extracted.
    #[test]
    fn a_citation_after_chinese_prose_is_extracted() {
        let targets: Vec<Target> = extract("见ADR-0042")
            .into_iter()
            .map(|(_, target)| target)
            .collect();
        assert_eq!(targets, vec![Target::Adr("0042".to_string())]);
    }

    /// A link out of `docs/` (even to an unreadable or enormous tree) is not
    /// part of the scan.
    #[cfg(unix)]
    #[test]
    fn a_directory_symlink_out_of_docs_is_not_followed() {
        let tree = Tree::new("symlink-outside");
        tree.file("outside.md", "See ADR-9999.\n");
        std::os::unix::fs::symlink(tree.root.join("outside.md"), tree.root.join("docs/loop.md"))
            .expect("create the file symlink");
        std::os::unix::fs::symlink(&tree.root, tree.root.join("docs/up"))
            .expect("create the directory symlink");
        assert!(tree.check().findings.is_empty());
    }

    /// A directory whose name looks like an ADR is not an ADR: the citation
    /// must fail as "no such ADR" with the citing line, not as a read error.
    #[test]
    fn a_directory_named_like_an_adr_is_not_an_adr() {
        let tree = Tree::new("adr-directory");
        tree.dir("docs/adr/9999-ghost.md");
        tree.file("docs/note.md", "See ADR-9999.\n");
        let findings = tree.check().findings;
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert!(findings[0].to_string().contains("no such ADR"), "{}", findings[0]);
    }

    #[test]
    fn a_non_ascii_adr_filename_is_ignored_without_panicking() {
        let tree = Tree::new("non-ascii-adr");
        tree.file("docs/adr/é-notes.md", "# notes\n");
        assert_eq!(tree.check().findings.len(), 0);
    }

    #[test]
    fn a_dated_amendment_is_not_a_banner_by_adr() {
        let content = "> **Amended by ADR-0002**: x\n\
                       > **Amended 2026-10-01 (#470)**: y\n\
                       > **Amended by the 2026-11-04 update below**: z\n\
                       > **Partly superseded by the 2026-09-26 update**: w\n";
        assert_eq!(banner_count(content), 1);
    }

    #[test]
    fn a_malformed_by_adr_label_is_not_a_banner() {
        let content = "> **Amended by ADR-**: x\n> **Amended by ADR-NNNN**: y\n";
        assert_eq!(banner_count(content), 0);
    }

    #[test]
    fn a_five_digit_banner_number_is_not_a_banner() {
        assert_eq!(banner_count("> **Amended by ADR-00012**: x\n"), 0);
    }

    /// The four-digit check must not slice inside a multi-byte character.
    #[test]
    fn a_non_ascii_banner_label_is_not_a_banner() {
        assert_eq!(banner_count("> **Amended by ADR-éaé**: x\n"), 0);
    }

    #[test]
    fn three_banners_are_reported_and_two_are_not() {
        let tree = Tree::new("banner-count");
        tree.file(
            "docs/adr/0002-three.md",
            "> **Amended by ADR-0001**: a\n> **Reopened by ADR-0001**: b\n\
             > **Retired by ADR-0001**: c\n",
        );
        tree.file(
            "docs/adr/0003-two.md",
            "> **Amended by ADR-0001**: a\n> **Reopened by ADR-0001**: b\n",
        );
        let warnings = tree.check().warnings;
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("0002-three"), "{warnings:?}");
        assert!(warnings[0].contains("3 amendment banners"), "{warnings:?}");
    }

    /// A research snapshot's ADR and doc-path citations name things that
    /// outlive the commit, so they are checked like a live doc's.
    #[test]
    fn research_adr_and_path_citations_are_checked() {
        let tree = Tree::new("research-citations");
        tree.file(
            "docs/research/snapshot.md",
            "See ADR-9999 and `docs/research/gone.md`.\n",
        );
        let findings = tree.check().findings;
        assert_eq!(findings.len(), 2, "{findings:?}");
        assert!(
            findings
                .iter()
                .all(|finding| finding.path == "docs/research/snapshot.md")
        );
    }

    /// Its source pins are dated evidence about a past tree: skipped there,
    /// checked in a live doc.
    #[test]
    fn research_source_pins_are_not_checked_but_live_pins_are() {
        let tree = Tree::new("research-pins");
        tree.file("docs/research/snapshot.md", "`src/bridge/gone.rs:12`\n");
        assert!(tree.check().findings.is_empty());
        tree.file("docs/note.md", "`src/bridge/gone.rs:12`\n");
        assert_eq!(tree.check().findings.len(), 1);
    }

    fn main_source() -> String {
        std::fs::read_to_string(crate::repo_root().join("xtask/src/main.rs"))
            .expect("the xtask entry point must be readable")
    }

    #[test]
    fn the_command_is_registered() {
        assert!(
            main_source().contains("\"check-doc-links\" => doc_links::run()"),
            "the dispatch arm must exist"
        );
    }

    /// The usage line and the unknown-task line are the two help strings; the
    /// third occurrence is the dispatch arm itself.
    #[test]
    fn the_help_texts_list_the_command() {
        assert!(
            main_source().matches("check-doc-links").count() >= 3,
            "both help texts must name the task"
        );
    }

    /// The command must live in the ungated `docs-drift` job, not `Check`:
    /// `Check` is `classify`-gated, so a docs-only PR would never run it.
    #[test]
    fn ci_runs_the_command_in_the_docs_job() {
        let ci = std::fs::read_to_string(crate::repo_root().join(".github/workflows/ci.yml"))
            .expect("CI must be readable");
        let job = ci
            .split("\n  docs-drift:")
            .nth(1)
            .and_then(|rest| rest.split("\n  audit:").next())
            .expect("the docs-drift job must exist");
        assert!(job.contains("cargo xtask check-doc-links"));
        assert!(
            !job.contains("needs: classify"),
            "a classify-gated job would skip the docs-only PRs this guard is for"
        );
    }

    /// The first `bash` block is the verification loop; the descriptive section
    /// below it also names the command and must not satisfy this test.
    #[test]
    fn the_verification_loop_runs_the_command() {
        let contributing = std::fs::read_to_string(crate::repo_root().join("CONTRIBUTING.md"))
            .expect("CONTRIBUTING.md must be readable");
        let block = contributing
            .split("```bash")
            .nth(1)
            .and_then(|rest| rest.split("```").next())
            .expect("the verification-loop block must exist");
        assert!(block.contains("cargo xtask check-doc-links"));
    }

    #[test]
    fn a_clean_tree_runs_to_success() {
        let tree = Tree::new("exit-clean");
        tree.file("docs/note.md", "ADR-0001\n");
        let mut output = Vec::new();
        assert_eq!(run_with(&tree.root, &mut output), 0);
        assert!(output.is_empty());
    }

    #[test]
    fn a_dangling_citation_runs_to_failure() {
        let tree = Tree::new("exit-failure");
        tree.file("docs/note.md", "ADR-9999\n");
        let mut output = Vec::new();
        assert_eq!(run_with(&tree.root, &mut output), 1);
        let text = String::from_utf8(output).expect("the report is UTF-8");
        assert!(text.contains("ADR-9999"), "{text}");
    }

    /// A banner warning is printed but never turns a clean tree into a failure.
    #[test]
    fn a_banner_warning_is_printed_and_runs_to_success() {
        let tree = Tree::new("exit-warning");
        tree.file(
            "docs/adr/0002-banners.md",
            "> **Amended by ADR-0001**: a\n> **Reopened by ADR-0001**: b\n\
             > **Retired by ADR-0001**: c\n",
        );
        let mut output = Vec::new();
        assert_eq!(run_with(&tree.root, &mut output), 0);
        let text = String::from_utf8(output).expect("the report is UTF-8");
        assert!(
            text.contains("warning: docs/adr/0002-banners.md: 3 amendment banners"),
            "{text}"
        );
    }

    /// The citation forms: a position, a marked-up word, or a hyphenated slug.
    /// A bare English word after `pitfall` is prose and must not fail — which is
    /// also the one blind spot the doc comment on [`citations`] records.
    #[test]
    fn a_citation_is_a_position_a_marked_word_or_a_hyphenated_slug() {
        let known = BTreeSet::from(["attach".to_string()]);
        let scan = |text: &str| {
            citations(text)
                .into_iter()
                .filter(|citation| citation.is_citation(&known))
                .map(|citation| citation.token)
                .collect::<Vec<_>>()
        };
        assert_eq!(scan("// (AGENTS.md #13)"), ["#13"]);
        assert_eq!(scan("see pitfall 11 for the rule"), ["11"]);
        assert_eq!(scan("请参见已知坑 #12"), ["#12"]);
        assert_eq!(scan("// (pitfall `typo-slug`)"), ["typo-slug"]);
        assert_eq!(scan("// pitfall card-repaintz"), ["card-repaintz"]);
        assert_eq!(scan("see *pitfall attach*"), ["attach"]);
        assert_eq!(scan("see pitfall `attach`"), ["attach"]);
        // Prose, including the sentence the review used: a bare word is not a
        // citation, or every sentence naming the term would fail.
        assert_eq!(scan("This pitfall is easy to miss."), Vec::<String>::new());
        assert_eq!(
            scan("the pitfall list, and pitfalls in general"),
            Vec::<String>::new()
        );
        assert_eq!(scan("docs/adr/0084-pitfall-slugs.md"), Vec::<String>::new());
    }

    /// The slug set is the index's own bullets, and only that section's.
    #[test]
    fn the_slug_set_comes_from_the_agents_index() {
        let content = "# AGENTS\n\n## Known pitfalls\n\n- **`attach`** — a\n\
                       - **`card-repaints`** — b\n\n## Next\n\n- **`not-a-pitfall`** — c\n";
        assert_eq!(
            parse_slugs(content).into_iter().collect::<Vec<_>>(),
            ["attach", "card-repaints"]
        );
        let real = pitfall_slugs(&crate::repo_root()).expect("the repository index must parse");
        assert!(real.contains("card-repaints") && real.len() >= 10, "{real:?}");
    }

    /// A position and an unknown slug are both findings, quoted with their line.
    #[test]
    fn a_pitfall_citation_that_does_not_resolve_is_a_finding() {
        let slugs = BTreeSet::from(["attach".to_string()]);
        let (findings, checked) = pitfall_findings(
            "src/planted.rs",
            "// (AGENTS.md #13)\nlet x = 1; // (pitfall `typo-slug`)\n",
            &slugs,
        );
        assert_eq!(checked, 2);
        let reported: Vec<String> = findings.iter().map(ToString::to_string).collect();
        assert_eq!(
            reported,
            [
                "src/planted.rs:1: dangling AGENTS.md #13 — a pitfall is cited by its slug, not by position (ADR-0084)",
                "src/planted.rs:2: dangling pitfall typo-slug — no such slug in AGENTS.md's Known pitfalls",
            ]
        );
    }

    /// A resolved slug, and the frozen map, are not findings.
    #[test]
    fn a_resolved_slug_and_the_slug_adr_are_accepted() {
        let slugs = BTreeSet::from(["attach".to_string()]);
        let (findings, checked) = pitfall_findings("src/clean.rs", "// see pitfall `attach`\n", &slugs);
        assert_eq!((findings.len(), checked), (0, 1));
        let (exempt, checked) = pitfall_findings(
            "docs/adr/0084-pitfall-slugs.md",
            "a pitfall 15 was added and then deleted\n",
            &slugs,
        );
        assert_eq!((exempt.len(), checked), (0, 0));
    }

    /// The source tree is scanned: a citation planted in a doc comment fails the
    /// command, naming the file and line.
    #[test]
    fn a_pitfall_citation_in_a_source_comment_fails_the_guard() {
        let tree = Tree::new("pitfall-src");
        tree.file("src/planted.rs", "// (AGENTS.md #13)\n");
        let mut output = Vec::new();
        assert_eq!(run_with(&tree.root, &mut output), 1);
        let text = String::from_utf8(output).expect("the report is UTF-8");
        assert!(text.contains("src/planted.rs:1"), "{text}");
        assert!(text.contains("not by position"), "{text}");
    }

    /// Removing a slug from the index while citations remain fails the whole
    /// command, not just the parser.
    #[test]
    fn a_bullet_removed_from_the_index_fails_the_guard() {
        let tree = Tree::new("pitfall-index");
        tree.file("docs/note.md", "see pitfall `attach`\n");
        let mut output = Vec::new();
        assert_eq!(run_with(&tree.root, &mut output), 0);
        tree.file(
            PITFALL_DOC,
            "# AGENTS\n\n## Known pitfalls\n\n- **`card-repaints`** — renamed.\n",
        );
        let mut output = Vec::new();
        assert_eq!(run_with(&tree.root, &mut output), 1);
        let text = String::from_utf8(output).expect("the report is UTF-8");
        assert!(
            text.contains("docs/note.md:1") && text.contains("attach"),
            "{text}"
        );
    }

    /// The acceptance criterion's "passes on the tree", with a plausibility
    /// floor so a scan that reads nothing cannot pass vacuously.
    #[test]
    fn the_repository_tree_has_no_dangling_citations() {
        let report = check_tree(&crate::repo_root()).expect("the repository must scan");
        assert!(
            report.checked > 1_000,
            "only {} citations were checked — the scan is not reading the docs",
            report.checked
        );
        assert!(
            report.pitfall_refs > 40,
            "only {} pitfall citations were resolved — the pitfall pass is not running",
            report.pitfall_refs
        );
        assert!(
            report.findings.is_empty(),
            "dangling citations:\n{}",
            report
                .findings
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
}
