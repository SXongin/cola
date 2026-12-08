//! The structure ratchet: `cargo xtask check-structure` (spec #1117, decided in
//! #1109).
//!
//! The code contract's rules are enforced against one committed baseline,
//! `xtask/structure-baseline.json`, with six counters:
//!
//! 1. **Function complexity** — `clippy::cognitive_complexity` (threshold 25)
//!    and `clippy::too_many_lines` (threshold 100) on the production bin
//!    target. Entries are keyed by file + function name + metric, so a rename
//!    or a file move is a move, not a new offender.
//! 2. **File size** — a production file may not cross 2,000 lines for the
//!    first time, and a baselined file may not exceed its recorded size by
//!    more than 10%.
//! 3. **`#[allow(clippy::too_many_arguments)]`** — the 68 existing sites are
//!    grandfathered. A new one must carry a reason and a tracking issue
//!    (`#NNN`) on the attribute itself, or in the comment beside it.
//! 4. **`#[cfg(test)]` production sites** — counted per file; a new one fails.
//!    The test surface is out of scope — it is the test contract's: a `tests/`
//!    directory, `fixtures/`, and any module a parent declares `#[cfg(test)]`
//!    (`main.rs` / `lib.rs` included), whether it lives in a `mod.rs`, a
//!    `tests.rs` or a `test_server.rs`.
//! 5. **`["tag"]` probes** — card JSON may be built and probed only inside
//!    `src/feishu/card`. Outside it, every line is on the baseline's
//!    allow-list; no new line may appear.
//! 6. **Comment ratio** — comment lines may be at most 35% of a production
//!    file's production region (`//`, `///` and `//!` alike). Every file over
//!    the budget is baselined at its current ratio, and no baselined file may
//!    raise it; an entry survives a drop below the budget, so a file cannot be
//!    unbaselined and climb back to just under 35%. The 40-line module-doc cap
//!    and the intent test stay review-only. The production region ends at the
//!    last `#[cfg(test)]` that decorates a `mod`, so an item-level test helper
//!    does not turn the rest of the file into test code (#1071, #1316).
//!
//! `--bless` rewrites the baseline from the tree and refuses to raise a value:
//! its first job is to record a removal (or a rename that keeps its body) as a
//! *lower* baseline. Seeding a missing baseline is the one mode that takes the
//! tree as it is.
//! The only way up is a reviewable edit of the JSON in a diff.
//!
//! Thresholds live in `clippy.toml`, so a toolchain bump cannot silently move
//! the bar: clippy reads them, and this guard consumes clippy's findings.
//!
//! Like the other `check-*` guards, a failure to read the tree or run clippy is
//! a loud error — a guard that fails open is no guard.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::source_scan;

/// The committed baseline, relative to the repository root.
pub(crate) const BASELINE_REL: &str = "xtask/structure-baseline.json";

/// A production file may not cross this many lines for the first time.
pub(crate) const FILE_LINES_LIMIT: usize = 2_000;

/// How far a baselined file may grow above its recorded size, in percent.
pub(crate) const FILE_GROWTH_PERCENT: usize = 10;

/// clippy's `too_many_lines` threshold, mirrored from `clippy.toml`. The
/// scores themselves come from clippy; this mirrors the pinned file.
pub(crate) const TOO_MANY_LINES_THRESHOLD: usize = 100;

/// The floor for a member to enter an impl-attributed entry's fingerprint: a
/// superset of clippy's threshold, so the member clippy scores is always in
/// the set even where the two line counts disagree by a few lines.
const IMPL_MEMBER_FLOOR: usize = TOO_MANY_LINES_THRESHOLD / 2;

/// A baselined file's comment share may not exceed this percentage of its
/// production region. New files are held to the same ceiling.
pub(crate) const COMMENT_BUDGET_PERCENT: usize = 35;

/// The baseline schema version. Version 2 added the comment-ratio counter; a
/// version-1 baseline is seeded from the tree on the next `--bless` instead of
/// being checked against an empty list.
pub(crate) const BASELINE_VERSION: u32 = 2;

/// The literal counted by counter 4 and policed by counter 5.
const CFG_TEST: &str = "#[cfg(test)]";
const TAG_PROBE: &str = "[\"tag\"]";

/// The card module owns card JSON; every `["tag"]` probe outside it is a seam
/// leak the baseline allow-lists one line at a time.
const CARD_PREFIX: &str = "src/feishu/card/";

// ---------------------------------------------------------------------------
// The baseline
// ---------------------------------------------------------------------------

/// One clippy metric an entry records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Metric {
    CognitiveComplexity,
    TooManyLines,
}

impl Metric {
    fn name(self) -> &'static str {
        match self {
            Self::CognitiveComplexity => "cognitive_complexity",
            Self::TooManyLines => "too_many_lines",
        }
    }
}

/// One function offender's score.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct FunctionEntry {
    pub(crate) path: String,
    pub(crate) function: String,
    pub(crate) metric: Metric,
    pub(crate) value: u64,
    /// [`body_fingerprint`] of the item: what makes a rename a move and a
    /// delete-and-add new growth.
    pub(crate) body: String,
}

/// One production file's recorded line count (only files over the cap).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct FileEntry {
    pub(crate) path: String,
    pub(crate) lines: usize,
}

/// One grandfathered `#[allow(clippy::too_many_arguments)]`.
///
/// The key is the file plus the owning `impl`/`trait` and the function name
/// (`impl Handles::new`), so it survives a line shift and an insertion
/// elsewhere in the file. Two same-named methods live in different owners, so
/// the identity is unique; a new allow therefore has no key to inherit.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct AllowEntry {
    pub(crate) path: String,
    pub(crate) function: String,
}

/// One file's `#[cfg(test)]` count.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct CfgTestEntry {
    pub(crate) path: String,
    pub(crate) count: usize,
}

/// One file's allow-listed `["tag"]` probe lines, as trimmed source text.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct TagProbeEntry {
    pub(crate) path: String,
    pub(crate) lines: Vec<String>,
}

/// One production file's comment ratio at the baseline's seeding.
///
/// The ratio is kept as its two counts so a comparison is exact integer
/// arithmetic — `comments / lines`, never a rounded percentage that hides a
/// one-line increase.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct CommentRatioEntry {
    pub(crate) path: String,
    pub(crate) comments: usize,
    pub(crate) lines: usize,
}

/// The committed baseline: every value is a ceiling, never a target.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Baseline {
    pub(crate) version: u32,
    #[serde(default)]
    pub(crate) functions: Vec<FunctionEntry>,
    #[serde(default)]
    pub(crate) files: Vec<FileEntry>,
    #[serde(default)]
    pub(crate) too_many_arguments: Vec<AllowEntry>,
    #[serde(default)]
    pub(crate) cfg_test: Vec<CfgTestEntry>,
    #[serde(default)]
    pub(crate) tag_probes: Vec<TagProbeEntry>,
    #[serde(default)]
    pub(crate) comment_ratio: Vec<CommentRatioEntry>,
}

impl Baseline {
    /// The baseline this scan records. `previous` is the committed baseline,
    /// or `None` when seeding a missing file.
    ///
    /// Every rule violation refuses the bless — an upward value is never
    /// written. A file's recorded size is additionally clamped to the previous
    /// one, so growth inside the 10% headroom is not baked in as the new floor.
    pub(crate) fn next(scan: &Scan, previous: Option<&Baseline>) -> Result<Self, Vec<String>> {
        if let Some(previous) = previous {
            let violations = check(scan, previous);
            if !violations.is_empty() {
                return Err(violations);
            }
        }

        let mut next = Self {
            version: BASELINE_VERSION,
            functions: scan.function_entries(),
            files: scan
                .files
                .iter()
                .filter(|file| file.lines > FILE_LINES_LIMIT)
                .map(|file| FileEntry {
                    path: file.path.clone(),
                    lines: file.lines,
                })
                .collect(),
            too_many_arguments: scan.allow_entries(),
            cfg_test: scan.cfg_test_entries(),
            tag_probes: scan.tag_probe_entries(),
            comment_ratio: scan.comment_ratio_entries(),
        };
        if let Some(previous) = previous {
            for old in &previous.comment_ratio {
                let Some(current) = scan.comment_ratios.iter().find(|ratio| ratio.path == old.path) else {
                    // The file left the production surface; its entry goes.
                    continue;
                };
                if next.comment_ratio.iter().any(|entry| entry.path == current.path) {
                    continue;
                }
                // A file that dropped under the budget is not in the seeded
                // list, but its entry stays as the stricter ceiling. An empty
                // production region has no ratio of its own, so its last
                // non-empty ceiling is carried unchanged — never 0/0, which
                // could not be compared.
                next.comment_ratio.push(if current.lines == 0 {
                    old.clone()
                } else {
                    CommentRatioEntry {
                        path: current.path.clone(),
                        comments: current.comments,
                        lines: current.lines,
                    }
                });
            }
            for file in &mut next.files {
                if let Some(old) = previous.files.iter().find(|old| old.path == file.path) {
                    file.lines = file.lines.min(old.lines);
                }
            }
            next.files.retain(|file| file.lines > FILE_LINES_LIMIT);
        }
        next.sort();
        Ok(next)
    }

    fn sort(&mut self) {
        self.functions.sort();
        self.files.sort();
        self.too_many_arguments.sort();
        self.cfg_test.sort();
        self.tag_probes.sort();
        self.comment_ratio.sort();
    }
}

// ---------------------------------------------------------------------------
// The scan
// ---------------------------------------------------------------------------

/// A function offender at its current location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FunctionScore {
    pub(crate) path: String,
    pub(crate) function: String,
    pub(crate) metric: Metric,
    pub(crate) value: u64,
    /// 1-based, for the violation message only.
    pub(crate) line: usize,
    /// See [`FunctionEntry::body`].
    pub(crate) body: String,
}

/// A production file's production-line count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileSize {
    pub(crate) path: String,
    pub(crate) lines: usize,
}

/// One `#[allow(clippy::too_many_arguments)]` site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AllowSite {
    pub(crate) path: String,
    pub(crate) line: usize,
    pub(crate) function: String,
    /// A reason plus a tracking issue, see [`rationale_is_tracked`].
    pub(crate) tracked: bool,
}

/// One production file's `#[cfg(test)]` lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CfgTestSites {
    pub(crate) path: String,
    pub(crate) lines: Vec<usize>,
}

/// One production file's comment ratio, measured over its production region.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommentRatio {
    pub(crate) path: String,
    pub(crate) comments: usize,
    pub(crate) lines: usize,
}

/// One `["tag"]` probe outside the card module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TagProbe {
    pub(crate) path: String,
    pub(crate) line: usize,
    pub(crate) text: String,
}

/// Everything the six counters measure on one tree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Scan {
    pub(crate) functions: Vec<FunctionScore>,
    pub(crate) files: Vec<FileSize>,
    pub(crate) allows: Vec<AllowSite>,
    pub(crate) cfg_test: Vec<CfgTestSites>,
    pub(crate) tag_probes: Vec<TagProbe>,
    pub(crate) comment_ratios: Vec<CommentRatio>,
}

impl Scan {
    fn function_entries(&self) -> Vec<FunctionEntry> {
        self.functions
            .iter()
            .map(|score| FunctionEntry {
                path: score.path.clone(),
                function: score.function.clone(),
                metric: score.metric,
                value: score.value,
                body: score.body.clone(),
            })
            .collect()
    }

    fn allow_entries(&self) -> Vec<AllowEntry> {
        let mut entries: Vec<AllowEntry> = self
            .allows
            .iter()
            .map(|site| AllowEntry {
                path: site.path.clone(),
                function: site.function.clone(),
            })
            .collect();
        // No dedup: two sites may share a key, and the key's count is its
        // allowance — collapsing them would bless a baseline that fails itself.
        entries.sort();
        entries
    }

    fn cfg_test_entries(&self) -> Vec<CfgTestEntry> {
        self.cfg_test
            .iter()
            .filter(|file| !file.lines.is_empty())
            .map(|file| CfgTestEntry {
                path: file.path.clone(),
                count: file.lines.len(),
            })
            .collect()
    }

    fn tag_probe_entries(&self) -> Vec<TagProbeEntry> {
        let mut by_path: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for probe in &self.tag_probes {
            by_path
                .entry(probe.path.clone())
                .or_default()
                .push(probe.text.clone());
        }
        by_path
            .into_iter()
            .map(|(path, mut lines)| {
                lines.sort();
                TagProbeEntry { path, lines }
            })
            .collect()
    }

    /// Every file over the budget, at its measured ratio — the seeding half.
    ///
    /// A file under the budget gets no entry, but a previously baselined one
    /// keeps its entry: `Baseline::next` carries a lower ratio forward below
    /// the budget, so dropping under it cannot unbaseline the file and let a
    /// later rise back to just under 35% pass.
    fn comment_ratio_entries(&self) -> Vec<CommentRatioEntry> {
        self.comment_ratios
            .iter()
            .filter(|ratio| over_comment_budget(ratio))
            .map(|ratio| CommentRatioEntry {
                path: ratio.path.clone(),
                comments: ratio.comments,
                lines: ratio.lines,
            })
            .collect()
    }
}

fn over_comment_budget(ratio: &CommentRatio) -> bool {
    ratio.comments * 100 > ratio.lines * COMMENT_BUDGET_PERCENT
}

/// Whether `candidate`'s comment share is larger than `ceiling`'s, as exact
/// integer arithmetic. A zero-line region has no share: an empty candidate
/// cannot exceed one, and an empty ceiling is 0%, so any comment exceeds it.
fn exceeds_comment_ratio(candidate: &CommentRatio, ceiling: &CommentRatioEntry) -> bool {
    if candidate.lines == 0 {
        return false;
    }
    if ceiling.lines == 0 {
        return candidate.comments > 0;
    }
    candidate.comments * ceiling.lines > ceiling.comments * candidate.lines
}

// ---------------------------------------------------------------------------
// The check
// ---------------------------------------------------------------------------

/// Every violation of the contract's six counters, one line each, in a stable
/// order (functions, files, allows, `cfg(test)`, tag probes, comment ratios).
pub(crate) fn check(scan: &Scan, baseline: &Baseline) -> Vec<String> {
    let mut violations = function_violations(scan, baseline);
    violations.extend(file_violations(scan, baseline));
    violations.extend(allow_violations(scan, baseline));
    violations.extend(cfg_test_violations(scan, baseline));
    violations.extend(tag_probe_violations(scan, baseline));
    violations.extend(comment_ratio_violations(scan, baseline));
    violations
}

fn function_violations(scan: &Scan, baseline: &Baseline) -> Vec<String> {
    let mut existing: Vec<&FunctionEntry> = baseline.functions.iter().collect();
    let mut appeared: Vec<&FunctionScore> = Vec::new();
    let mut violations = Vec::new();

    for score in &scan.functions {
        let found = existing.iter().position(|entry| {
            entry.path == score.path && entry.function == score.function && entry.metric == score.metric
        });
        match found {
            Some(index) => {
                let entry = existing.remove(index);
                if score.value > entry.value {
                    violations.push(format!(
                        "{}:{}: {} — {} {} is worse than the baseline's {}",
                        score.path,
                        score.line,
                        score.function,
                        score.metric.name(),
                        score.value,
                        entry.value
                    ));
                } else if impl_attributed(&score.function)
                    && !score.body.is_empty()
                    && !entry.body.is_empty()
                    && score.body != entry.body
                {
                    // The entry is named after its impl because clippy's span
                    // is the `async_trait` attribute; it cannot tell which
                    // member it scores, so a replacement member at the same
                    // score must not inherit the entry.
                    violations.push(format!(
                        "{}:{}: {} — the impl's long members changed, and an impl-attributed \
                         entry cannot tell which method it scores",
                        score.path, score.line, score.function
                    ));
                }
            }
            None => appeared.push(score),
        }
    }

    // A rename keeps the body and a file move keeps the body: either way the
    // fingerprint is unchanged. An equal score alone is not enough — that is
    // exactly what a same-file delete-and-add scores — so an appeared entry
    // pairs only with a vanished one whose body it reproduces.
    for score in appeared {
        let vanished = existing.iter().position(|entry| {
            entry.metric == score.metric
                && entry.value == score.value
                && !score.body.is_empty()
                && entry.body == score.body
        });
        if let Some(index) = vanished {
            existing.remove(index);
        } else {
            violations.push(format!(
                "{}:{}: {} — {} {} is a new offender",
                score.path,
                score.line,
                score.function,
                score.metric.name(),
                score.value
            ));
        }
    }
    violations
}

/// Whether an entry is named after its `impl`/`trait` (an `async_trait` span
/// that names no function).
fn impl_attributed(function: &str) -> bool {
    function.starts_with("impl ")
}

fn file_violations(scan: &Scan, baseline: &Baseline) -> Vec<String> {
    let mut violations = Vec::new();
    for file in &scan.files {
        match baseline.files.iter().find(|entry| entry.path == file.path) {
            Some(entry) => {
                let ceiling = entry.lines + entry.lines * FILE_GROWTH_PERCENT / 100;
                if file.lines > ceiling {
                    violations.push(format!(
                        "{}:1: file_lines — {} production lines exceeds the baselined {} by more \
                         than {}%",
                        file.path, file.lines, entry.lines, FILE_GROWTH_PERCENT
                    ));
                }
            }
            None if file.lines > FILE_LINES_LIMIT => {
                violations.push(format!(
                    "{}:1: file_lines — {} production lines crosses the {}-line cap for a new file",
                    file.path, file.lines, FILE_LINES_LIMIT
                ));
            }
            None => {}
        }
    }
    violations
}

fn allow_violations(scan: &Scan, baseline: &Baseline) -> Vec<String> {
    // One key may carry more than one site — two `impl Foo` blocks in one file,
    // or two attributes on one function — so the baseline's count for the key
    // is the allowance, and any site past it has to be tracked.
    let mut allowed: BTreeMap<(&str, &str), usize> = BTreeMap::new();
    for entry in &baseline.too_many_arguments {
        *allowed
            .entry((entry.path.as_str(), entry.function.as_str()))
            .or_default() += 1;
    }
    let mut groups: BTreeMap<(&str, &str), Vec<&AllowSite>> = BTreeMap::new();
    for site in &scan.allows {
        groups
            .entry((site.path.as_str(), site.function.as_str()))
            .or_default()
            .push(site);
    }

    let mut violations = Vec::new();
    for (key, sites) in groups {
        let capacity = allowed.get(&key).copied().unwrap_or(0);
        if capacity == 0 {
            // A key the baseline does not have is a new allow, tracked or not.
            for site in sites.iter().filter(|site| !site.tracked) {
                violations.push(format!(
                    "{}:{}: new #[allow(clippy::too_many_arguments)] on `{}` without a reason and                      a tracking issue — write `reason = \"… #NNN\"` in the attribute or a \
                     `// … #NNN` comment beside it",
                    site.path, site.line, key.1
                ));
            }
        } else if sites.len() > capacity {
            // The key is taken; a duplicate is not a new allow with a reason,
            // it is the same annotation twice.
            for site in sites.iter().skip(capacity) {
                violations.push(format!(
                    "{}:{}: duplicate #[allow(clippy::too_many_arguments)] on `{}` — the key is \
                     already in the baseline, and one function keeps one allow",
                    site.path, site.line, key.1
                ));
            }
        }
    }
    violations
}

fn cfg_test_violations(scan: &Scan, baseline: &Baseline) -> Vec<String> {
    let mut violations = Vec::new();
    for file in &scan.cfg_test {
        let allowed = baseline
            .cfg_test
            .iter()
            .find(|entry| entry.path == file.path)
            .map_or(0, |entry| entry.count);
        for line in file.lines.iter().skip(allowed) {
            violations.push(format!(
                "{}:{}: new #[cfg(test)] production site ({} in the file, baseline {})",
                file.path,
                line,
                file.lines.len(),
                allowed
            ));
        }
    }
    violations
}

/// A probe is matched as a multiset per file, not by line: the allow-list is
/// the source *text* (a reflow keeps its slot) and the Nth occurrence of a
/// repeated line is consumed by the Nth probe, in line order.
fn tag_probe_violations(scan: &Scan, baseline: &Baseline) -> Vec<String> {
    let mut violations = Vec::new();
    for probe in &scan.tag_probes {
        let allowed = baseline
            .tag_probes
            .iter()
            .find(|entry| entry.path == probe.path)
            .map(|entry| &entry.lines);
        let listed = allowed.is_some_and(|lines| {
            lines.iter().filter(|line| **line == probe.text).count()
                > scan
                    .tag_probes
                    .iter()
                    .filter(|other| {
                        other.path == probe.path && other.text == probe.text && other.line < probe.line
                    })
                    .count()
        });
        if !listed {
            violations.push(format!(
                "{}:{}: new `[\"tag\"]` probe outside src/feishu/card — build and probe card JSON \
                 through the card module, or allow-list this line in {BASELINE_REL}",
                probe.path, probe.line
            ));
        }
    }
    violations
}

/// A file over the comment budget must be on the baseline at no worse a ratio;
/// a file under it needs no entry. The comparison is the ratio, not a count:
/// production code may be added as long as the comment share does not rise.
fn comment_ratio_violations(scan: &Scan, baseline: &Baseline) -> Vec<String> {
    if baseline.version < BASELINE_VERSION {
        // A version-1 baseline predates this counter. `--bless` seeds it from
        // the tree; checking it against an empty list would refuse every file.
        return Vec::new();
    }
    let mut violations = Vec::new();
    for ratio in &scan.comment_ratios {
        match baseline
            .comment_ratio
            .iter()
            .find(|entry| entry.path == ratio.path)
        {
            Some(entry) => {
                if exceeds_comment_ratio(ratio, entry) {
                    violations.push(format!(
                        "{}:1: comment_ratio — {} comment lines of {} ({:.1}%) is above the \
                         baselined {} of {} ({:.1}%)",
                        ratio.path,
                        ratio.comments,
                        ratio.lines,
                        percent(ratio.comments, ratio.lines),
                        entry.comments,
                        entry.lines,
                        percent(entry.comments, entry.lines)
                    ));
                }
            }
            None if over_comment_budget(ratio) => {
                violations.push(format!(
                    "{}:1: comment_ratio — {} comment lines of {} ({:.1}%) crosses the {}% budget \
                     for a new file",
                    ratio.path,
                    ratio.comments,
                    ratio.lines,
                    percent(ratio.comments, ratio.lines),
                    COMMENT_BUDGET_PERCENT
                ));
            }
            None => {}
        }
    }
    violations
}

fn percent(part: usize, whole: usize) -> f64 {
    if whole == 0 {
        return 0.0;
    }
    part as f64 * 100.0 / whole as f64
}

/// The passing run's one-line report: the measured comment counter and how many
/// files sit over the budget at baseline.
fn comment_report(scan: &Scan) -> String {
    let comments: usize = scan.comment_ratios.iter().map(|ratio| ratio.comments).sum();
    let lines: usize = scan.comment_ratios.iter().map(|ratio| ratio.lines).sum();
    let over = scan
        .comment_ratios
        .iter()
        .filter(|ratio| over_comment_budget(ratio))
        .count();
    format!(
        "check-structure: ok — {} comment lines of {} production lines ({:.1}%), {} file(s) over \
         the {}% budget, all at baseline",
        comments,
        lines,
        percent(comments, lines),
        over,
        COMMENT_BUDGET_PERCENT
    )
}

// ---------------------------------------------------------------------------
// The command
// ---------------------------------------------------------------------------

/// `cargo xtask check-structure [--bless]`.
pub(crate) fn cli() {
    let mut bless = false;
    for arg in std::env::args().skip(2) {
        match arg.as_str() {
            "--bless" => bless = true,
            other => {
                eprintln!("unknown argument: {other}\nusage: cargo xtask check-structure [--bless]");
                std::process::exit(1);
            }
        }
    }

    let root = crate::repo_root();
    let baseline_path = root.join(BASELINE_REL);
    let previous = match std::fs::read_to_string(&baseline_path) {
        Ok(text) => match serde_json::from_str::<Baseline>(&text) {
            Ok(baseline) => Some(baseline),
            Err(error) => {
                eprintln!("error: {BASELINE_REL} is not a valid baseline: {error}");
                std::process::exit(1);
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            eprintln!("error: cannot read {BASELINE_REL}: {error}");
            std::process::exit(1);
        }
    };

    let scan = match scan_tree(&root) {
        Ok(scan) => scan,
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    };

    if bless {
        match Baseline::next(&scan, previous.as_ref()) {
            Ok(next) => {
                let json = serde_json::to_string_pretty(&next)
                    .map(|json| format!("{json}\n"))
                    .unwrap_or_else(|error| {
                        eprintln!("error: cannot serialise the baseline: {error}");
                        std::process::exit(1);
                    });
                if let Err(error) = std::fs::write(&baseline_path, json) {
                    eprintln!("error: cannot write {BASELINE_REL}: {error}");
                    std::process::exit(1);
                }
                eprintln!(
                    "check-structure: blessed {} function offender(s), {} file(s) over the cap, \
                     {} allow(s), {} cfg(test) site(s), {} tag probe(s), {} comment-ratio file(s)",
                    next.functions.len(),
                    next.files.len(),
                    next.too_many_arguments.len(),
                    next.cfg_test.iter().map(|entry| entry.count).sum::<usize>(),
                    next.tag_probes
                        .iter()
                        .map(|entry| entry.lines.len())
                        .sum::<usize>(),
                    next.comment_ratio.len(),
                );
            }
            Err(violations) => {
                for violation in &violations {
                    eprintln!("{violation}");
                }
                eprintln!(
                    "error: refusing --bless: {} violation(s). A bless never raises a value; \
                     lower the tree, or edit {BASELINE_REL} in the diff",
                    violations.len()
                );
                std::process::exit(1);
            }
        }
        return;
    }

    let Some(previous) = previous else {
        eprintln!("error: {BASELINE_REL} is missing — run `cargo xtask check-structure --bless` to seed it");
        std::process::exit(1);
    };
    let violations = check(&scan, &previous);
    if violations.is_empty() {
        eprintln!("{}", comment_report(&scan));
        return;
    }
    for violation in &violations {
        eprintln!("{violation}");
    }
    eprintln!(
        "error: {} structure violation(s) — the ratchet only moves down. Fix the offender, or \
         re-bless a removal with `cargo xtask check-structure --bless`",
        violations.len()
    );
    std::process::exit(1);
}

/// Every production module's line count — the number counter 2 ratchets —
/// without running clippy. `cargo xtask metrics` reads module growth from here
/// so the report and the guard cannot measure two different things.
pub(crate) fn module_sizes(root: &Path) -> Result<Vec<FileSize>, String> {
    let files = source_scan::read_sources(&root.join("src"), "metrics")?;
    let mut sizes = Vec::new();
    for file in &files {
        if !is_production_path(&file.path, &files) {
            continue;
        }
        sizes.push(FileSize {
            path: file.path.clone(),
            lines: production_lines_masked(&file.content, &masked(&file.content)),
        });
    }
    Ok(sizes)
}

/// Every counter on one tree: clippy for the functions, the sources for the
/// rest.
pub(crate) fn scan_tree(root: &Path) -> Result<Scan, String> {
    let mut scan = scan_sources(root)?;
    scan.functions = scan_functions(root)?;
    Ok(scan)
}

// ---------------------------------------------------------------------------
// The scan: clippy
// ---------------------------------------------------------------------------

/// Run clippy on the production bin target and read its two complexity lints.
fn scan_functions(root: &Path) -> Result<Vec<FunctionScore>, String> {
    let output = Command::new("cargo")
        .current_dir(root)
        .args([
            "clippy",
            "-p",
            "colark",
            "--bin",
            "cola",
            "--message-format=json",
            "--",
            "-W",
            "clippy::cognitive_complexity",
            "-W",
            "clippy::too_many_lines",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| format!("error: cannot run clippy: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "error: clippy exited {} while measuring the structure ratchet",
            output.status
        ));
    }
    let json = String::from_utf8_lossy(&output.stdout);
    let diagnostics = parse_clippy(&json)?;
    let mut sources: BTreeMap<String, String> = BTreeMap::new();
    let mut scores = Vec::with_capacity(diagnostics.len());
    for diagnostic in diagnostics {
        let content = sources.entry(diagnostic.path.clone()).or_default();
        if content.is_empty() {
            *content = std::fs::read_to_string(root.join(&diagnostic.path)).map_err(|error| {
                format!(
                    "error: cannot read {} to name a clippy finding: {error}",
                    diagnostic.path
                )
            })?;
        }
        scores.push(FunctionScore {
            function: function_name_at(content, diagnostic.line),
            body: body_fingerprint(content, diagnostic.line),
            path: diagnostic.path,
            metric: diagnostic.metric,
            value: diagnostic.value,
            line: diagnostic.line,
        });
    }
    Ok(scores)
}

/// A stable 64-bit fingerprint of the item at `line`: its masked body with all
/// whitespace removed. Comments and literals are already blanked, so a
/// reformat or a comment edit keeps the fingerprint while a semantic edit
/// changes it. Empty when the item has no body (a trait method declaration).
pub(crate) fn body_fingerprint(content: &str, line: usize) -> String {
    let masked = masked(content);
    let starts = line_starts(&masked);
    let start = starts.get(line.saturating_sub(1)).copied().unwrap_or_default();
    // An `async_trait` re-parented span points at the impl's attribute, so the
    // entry is named after the impl and cannot name the member it scores. Its
    // fingerprint is the impl's long members: editing one keeps it, replacing
    // one changes it, and adding or removing a short member does not.
    let line_end = masked[start..]
        .iter()
        .position(|byte| *byte == b'\n')
        .map(|offset| start + offset)
        .unwrap_or(masked.len());
    if trim(&masked[start..line_end]).starts_with(b"#")
        && let Some(header) = impl_header_after(&masked, start)
    {
        return impl_members_fingerprint(&masked, &comment_masked(content), header);
    }
    let Some(open) = item_body_open(&masked, start) else {
        return String::new();
    };
    let end = brace_end(&masked, open);
    let plain = comment_masked(content);
    format!("{:016x}", hash_span(&plain, open, end))
}

/// The whitespace-free, comment-free hash of `[start, end)`.
fn hash_span(masked: &[u8], start: usize, end: usize) -> u64 {
    let body: Vec<u8> = masked[start..end]
        .iter()
        .copied()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    fnv1a(&body)
}

/// The `impl` header on or within the few lines after `start`.
fn impl_header_after(masked: &[u8], start: usize) -> Option<usize> {
    let mut cursor = start;
    for _ in 0..8 {
        let line_end = masked[cursor..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|offset| cursor + offset)
            .unwrap_or(masked.len());
        if let Some(found) = find(&masked[cursor..line_end], b"impl ")
            && item_keyword_starts_line(masked, cursor + found)
        {
            return Some(cursor + found);
        }
        if line_end >= masked.len() {
            return None;
        }
        cursor = line_end + 1;
    }
    None
}

/// The impl's members whose bodies exceed clippy's line threshold, hashed.
fn impl_members_fingerprint(masked: &[u8], plain: &[u8], header: usize) -> String {
    let Some(brace) = find(&masked[header..], b"{").map(|offset| header + offset) else {
        return String::new();
    };
    let end = brace_end(masked, brace);
    let starts = line_starts(masked);
    let mut members: Vec<u64> = Vec::new();
    let mut depth = 0usize;
    let mut index = brace;
    while index < end {
        match masked[index] {
            b'{' => depth += 1,
            b'}' => depth = depth.saturating_sub(1),
            b'f' if depth == 1 => {
                if let Some((_, open, close)) = fn_member(masked, index, end) {
                    let lines = line_index(&starts, close).saturating_sub(line_index(&starts, open) + 1);
                    if lines > IMPL_MEMBER_FLOOR {
                        // The body, not the name: a rename keeps it, a
                        // replacement changes it.
                        members.push(hash_span(plain, open, close));
                    }
                    index = close;
                    continue;
                }
            }
            _ => {}
        }
        index += 1;
    }
    members.sort_unstable();
    let joined: Vec<String> = members.iter().map(|hash| format!("{hash:016x}")).collect();
    format!("{:016x}", fnv1a(joined.join("\n").as_bytes()))
}

/// A `fn` member at `at`: its name and the offsets of its body's braces.
fn fn_member(masked: &[u8], at: usize, end: usize) -> Option<(String, usize, usize)> {
    if at > 0 && is_identifier_byte(masked[at - 1]) {
        return None;
    }
    let rest = masked.get(at..end)?;
    if !rest.starts_with(b"fn") {
        return None;
    }
    let mut index = 2;
    let whitespace = index;
    while index < rest.len() && rest[index].is_ascii_whitespace() {
        index += 1;
    }
    if index == whitespace {
        return None;
    }
    let name_start = index;
    while index < rest.len() && is_identifier_byte(rest[index]) {
        index += 1;
    }
    if index == name_start {
        return None;
    }
    let name = String::from_utf8_lossy(&rest[name_start..index]).into_owned();
    let open = find(&rest[index..], b"{").map(|offset| at + index + offset)?;
    let close = brace_end(masked, open);
    Some((name, open, close))
}

/// The offset of the opening brace of the item starting at `start`, skipping
/// its attributes. `None` when the item has no block (a `;` terminator).
fn item_body_open(masked: &[u8], start: usize) -> Option<usize> {
    let mut index = start;
    loop {
        while index < masked.len() && masked[index].is_ascii_whitespace() {
            index += 1;
        }
        if masked.get(index) != Some(&b'#') {
            break;
        }
        let mut open = index + 1;
        if masked.get(open) == Some(&b'!') {
            open += 1;
        }
        if masked.get(open) != Some(&b'[') {
            break;
        }
        let mut depth = 0usize;
        while open < masked.len() {
            match masked[open] {
                b'[' => depth += 1,
                b']' => {
                    depth -= 1;
                    if depth == 0 {
                        open += 1;
                        break;
                    }
                }
                _ => {}
            }
            open += 1;
        }
        index = open;
    }
    let mut depth = 0usize;
    while index < masked.len() {
        match masked[index] {
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth = depth.saturating_sub(1),
            b'{' if depth == 0 => return Some(index),
            b';' if depth == 0 => return None,
            _ => {}
        }
        index += 1;
    }
    None
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// One complexity finding, before its function name is resolved against the
/// file (clippy's span starts at the function's declaration line).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RawDiagnostic {
    pub(crate) path: String,
    pub(crate) line: usize,
    pub(crate) metric: Metric,
    pub(crate) value: u64,
}

/// Parse `cargo clippy --message-format=json` output.
///
/// Only the two complexity lints are taken; every other diagnostic is
/// clippy's regular job. A line that is not a compiler message is build
/// output, not an error.
pub(crate) fn parse_clippy(json: &str) -> Result<Vec<RawDiagnostic>, String> {
    let mut diagnostics = Vec::new();
    for line in json.lines() {
        let Ok(record) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if record["reason"] != "compiler-message" {
            continue;
        }
        let message = &record["message"];
        let code = message["code"]["code"].as_str().unwrap_or_default();
        let metric = match code {
            "clippy::cognitive_complexity" => Metric::CognitiveComplexity,
            "clippy::too_many_lines" => Metric::TooManyLines,
            _ => continue,
        };
        let Some(span) = message["spans"]
            .as_array()
            .and_then(|spans| spans.iter().find(|span| span["is_primary"] == true))
        else {
            continue;
        };
        let path = span["file_name"].as_str().unwrap_or_default().replace('\\', "/");
        let Some(line) = span["line_start"].as_u64() else {
            continue;
        };
        let text = message["message"].as_str().unwrap_or_default();
        let Some(value) = first_integer(text) else {
            return Err(format!(
                "error: cannot read the score from a {code} diagnostic: {text}"
            ));
        };
        diagnostics.push(RawDiagnostic {
            path,
            line: line as usize,
            metric,
            value,
        });
    }
    Ok(diagnostics)
}

/// The first run of ASCII digits in `text` — the score in both lints'
/// messages (`… complexity of (35/25)`, `too many lines (168/100)`).
fn first_integer(text: &str) -> Option<u64> {
    let digits: String = text
        .chars()
        .skip_while(|ch| !ch.is_ascii_digit())
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// The name of the function a clippy span at `line` belongs to.
///
/// A span normally starts at the `fn` declaration. `async_trait` re-parents
/// the generated methods' spans onto the `#[async_trait]` attribute, where the
/// function name does not exist; those entries are named after the `impl` the
/// attribute decorates, which is unique per file and stable across edits.
pub(crate) fn function_name_at(content: &str, line: usize) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let start = line.saturating_sub(1).min(lines.len());
    let first = lines.get(start).map_or("", |text| text.trim());
    if first.starts_with('#') {
        for text in lines.iter().skip(start).take(60) {
            let text = text.trim();
            if text.starts_with("impl ") || text.starts_with("impl<") {
                return text.split('{').next().unwrap_or(text).trim().to_string();
            }
        }
    }
    for text in lines.iter().skip(start).take(60) {
        if let Some(name) = fn_name(text) {
            return name.to_string();
        }
    }
    "<anonymous>".to_string()
}

fn fn_name(line: &str) -> Option<&str> {
    let line = line.trim_start();
    if line.starts_with("//") {
        return None;
    }
    let mut search = line;
    while let Some(offset) = search.find("fn ") {
        let before = &search[..offset];
        let whole_word = before
            .chars()
            .next_back()
            .is_none_or(|ch| !is_identifier_continue(ch));
        let after = &search[offset + 3..];
        if whole_word {
            let name_len = after
                .find(|ch: char| !is_identifier_continue(ch))
                .unwrap_or(after.len());
            if name_len > 0
                && after
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_alphabetic() || ch == '_')
            {
                return Some(&after[..name_len]);
            }
        }
        search = &search[offset + 3..];
    }
    None
}

// ---------------------------------------------------------------------------
// The scan: the text counters
// ---------------------------------------------------------------------------

/// Every production source, read once and measured by counters 2–5.
fn scan_sources(root: &Path) -> Result<Scan, String> {
    let files = source_scan::read_sources(&root.join("src"), "structure")?;
    let mut scan = Scan::default();
    for file in &files {
        let masked = masked(&file.content);
        // A signature-cap silencer is a silencer in a test too: counter 3 sees
        // the whole tree, test surface included.
        scan.allows
            .extend(allow_sites(&file.path, &file.content, &masked));
        scan.tag_probes
            .extend(tag_probes(&file.path, &file.content, &masked));
        if !is_production_path(&file.path, &files) {
            continue;
        }
        scan.files.push(FileSize {
            path: file.path.clone(),
            lines: production_lines_masked(&file.content, &masked),
        });
        let (comments, lines) = comment_ratio_parts(&file.content, &masked);
        scan.comment_ratios.push(CommentRatio {
            path: file.path.clone(),
            comments,
            lines,
        });
        if let Some(sites) = cfg_test_sites(&file.path, &masked) {
            scan.cfg_test.push(sites);
        }
    }
    scan.allows
        .sort_by(|left, right| (&left.path, left.line).cmp(&(&right.path, right.line)));
    scan.files.sort_by(|left, right| left.path.cmp(&right.path));
    scan.comment_ratios
        .sort_by(|left, right| left.path.cmp(&right.path));
    Ok(scan)
}

/// The test surface is the test contract's: integration-test modules, the
/// fixtures a `rustc` invocation compiles, and any module a parent declares
/// `#[cfg(test)]` — `src/opencode/v2/tests.rs` and `src/codex/test_server.rs`
/// are test code even though they do not sit under a `tests/` directory.
fn is_production_path(path: &str, sources: &[source_scan::SourceFile]) -> bool {
    !(path.contains("/tests/") || path.contains("/fixtures/") || declared_cfg_test(path, sources))
}

/// Whether the file — or any module enclosing it — is declared `#[cfg(test)]`.
///
/// The parent module (`<dir>/mod.rs`, or `<dir>.rs` beside it) owns each
/// declaration, so the walk climbs from the file's own module up through every
/// ancestor directory: `src/opencode/live/provider.rs` is test code because
/// `src/opencode/mod.rs` says `#[cfg(test)] mod live;`.
fn declared_cfg_test(path: &str, sources: &[source_scan::SourceFile]) -> bool {
    let Some((mut dir, file)) = path.rsplit_once('/') else {
        return false;
    };
    let mut stem = if file == "mod.rs" {
        // `src/a/b/mod.rs` is the module `b`, declared in `src/a`.
        let Some((parent, module)) = dir.rsplit_once('/') else {
            return false;
        };
        dir = parent;
        module
    } else {
        let Some(stem) = file.strip_suffix(".rs") else {
            return false;
        };
        stem
    };
    loop {
        if !matches!(stem, "mod" | "lib" | "main") && declares_cfg_test_module_at(dir, stem, sources) {
            return true;
        }
        let Some((parent, module)) = dir.rsplit_once('/') else {
            return false;
        };
        dir = parent;
        stem = module;
    }
}

fn declares_cfg_test_module_at(dir: &str, stem: &str, sources: &[source_scan::SourceFile]) -> bool {
    // A directory module's declaration lives in its `mod.rs` (or the `x.rs`
    // beside it); a crate-root module's lives in `main.rs` / `lib.rs`.
    [
        format!("{dir}/mod.rs"),
        format!("{dir}.rs"),
        format!("{dir}/main.rs"),
        format!("{dir}/lib.rs"),
    ]
    .iter()
    .filter_map(|parent| sources.iter().find(|source| source.path == *parent))
    .any(|parent| declares_cfg_test_module(&parent.content, stem))
}

fn declares_cfg_test_module(content: &str, stem: &str) -> bool {
    let masked = masked(content);
    let lines: Vec<&[u8]> = masked.split(|byte| *byte == b'\n').collect();
    let declaration = format!("mod {stem};");
    for (index, line) in lines.iter().enumerate() {
        let text = trim(line);
        if !text.ends_with(declaration.as_bytes()) {
            continue;
        }
        if text
            .windows(CFG_TEST.len())
            .any(|window| window == CFG_TEST.as_bytes())
        {
            return true;
        }
        for above in lines[..index].iter().rev().take(6) {
            let above = trim(above);
            if above == CFG_TEST.as_bytes() {
                return true;
            }
            if above.is_empty() || above.starts_with(b"#") || above.starts_with(b"//") {
                continue;
            }
            break;
        }
    }
    false
}

/// A file's production lines: everything outside a `#[cfg(test)]` item.
///
/// The item's extent comes from the masked source (comments and literals
/// blanked), so a brace inside a fixture string cannot stretch the range and a
/// doc comment *mentioning* `#[cfg(test)]` is not a site at all.
#[cfg(test)]
pub(crate) fn production_lines(content: &str) -> usize {
    production_lines_masked(content, &masked(content))
}

fn production_lines_masked(content: &str, masked: &[u8]) -> usize {
    let total = content.lines().count();
    let starts = line_starts(masked);
    let mut excluded = 0usize;
    let mut search = 0usize;
    while let Some(found) = find(&masked[search..], CFG_TEST.as_bytes()) {
        let at = search + found;
        // The item lives after the attribute, which may share its line
        // (`#[cfg(test)] fn helper() {}`), and the whole item is test-only.
        let end = item_end(masked, at + CFG_TEST.len());
        let index = line_index(&starts, at) - 1;
        excluded += line_index(&starts, end).saturating_sub(index);
        search = end.max(at + CFG_TEST.len());
    }
    total.saturating_sub(excluded)
}

/// A production file's comment budget numbers: its comment lines and the
/// production lines they are measured against.
pub(crate) fn comment_ratio_parts(content: &str, masked: &[u8]) -> (usize, usize) {
    let cut = test_module_start(masked).unwrap_or(content.lines().count());
    let production: Vec<&str> = content.lines().take(cut).collect();
    let comments = production
        .iter()
        .filter(|line| line.trim_start().starts_with("//"))
        .count();
    (comments, production.len())
}

/// The 0-based line index of the last `#[cfg(test)]` that decorates a module,
/// or `None` for a file with no test module.
fn test_module_start(masked: &[u8]) -> Option<usize> {
    let starts = line_starts(masked);
    let mut last = None;
    let mut search = 0usize;
    while let Some(found) = find(&masked[search..], CFG_TEST.as_bytes()) {
        let at = search + found;
        search = at + CFG_TEST.len();
        // A macro's token stream is not parsed as items: a `#[cfg(test)] mod`
        // there is not the file's test module, while a real module nested in
        // another module still is.
        if decorates_module(masked, search) && !inside_macro(masked, at) {
            last = Some(line_index(&starts, at) - 1);
        }
    }
    last
}

/// Whether `at` sits inside a macro's tokens — an invocation's arguments or a
/// `macro_rules!` definition body.
///
/// A delimiter opens macro tokens when the token before it is `!`, or when it
/// follows `macro_rules! <name>`. Frames inherit: everything nested inside is
/// tokens too.
fn inside_macro(masked: &[u8], at: usize) -> bool {
    let mut stack: Vec<bool> = Vec::new();
    for index in 0..at {
        match masked[index] {
            b'{' | b'(' | b'[' => {
                let parent = stack.last().copied().unwrap_or(false);
                stack.push(parent || delimiter_opens_macro(masked, index));
            }
            b'}' | b')' | b']' => {
                stack.pop();
            }
            _ => {}
        }
    }
    stack.last().copied().unwrap_or(false)
}

fn delimiter_opens_macro(masked: &[u8], open: usize) -> bool {
    let mut before = open;
    while before > 0 && masked[before - 1].is_ascii_whitespace() {
        before -= 1;
    }
    if before > 0 && masked[before - 1] == b'!' && ends_with_identifier(masked, before - 1) {
        return true;
    }
    // `macro_rules! name { … }`: the delimiter follows the rule name, which
    // follows the macro's `!`. The name is any identifier token — unicode or
    // raw (`r#async`) — so stop at whitespace or `!`, never at the ASCII
    // identifier alphabet.
    let mut name = before;
    while name > 0 && !masked[name - 1].is_ascii_whitespace() && masked[name - 1] != b'!' {
        name -= 1;
    }
    if name == before {
        return false;
    }
    let mut bang = name;
    while bang > 0 && masked[bang - 1].is_ascii_whitespace() {
        bang -= 1;
    }
    if bang == 0 || masked[bang - 1] != b'!' {
        return false;
    }
    let mut keyword = bang - 1;
    while keyword > 0 && masked[keyword - 1].is_ascii_whitespace() {
        keyword -= 1;
    }
    const RULES: &[u8] = b"macro_rules";
    let start = keyword.saturating_sub(RULES.len());
    keyword >= RULES.len()
        && masked[..keyword].ends_with(RULES)
        && (start == 0 || !is_identifier_byte(masked[start - 1]))
}

/// Whether the char ending just before `end` can end an identifier or path —
/// the token a macro invocation's `!` follows (`name!`, `path::name!`, `π!`).
fn ends_with_identifier(masked: &[u8], end: usize) -> bool {
    String::from_utf8_lossy(&masked[..end])
        .chars()
        .next_back()
        .is_some_and(|ch| ch == '_' || ch.is_alphanumeric())
}

/// Whether the attributes after a `#[cfg(test)]` lead to a `mod` item, skipping
/// further attributes and the visibility (`pub`, `pub(crate)`, `pub(in …)`).
fn decorates_module(masked: &[u8], mut at: usize) -> bool {
    loop {
        while at < masked.len() && masked[at].is_ascii_whitespace() {
            at += 1;
        }
        if !masked[at..].starts_with(b"#[") {
            break;
        }
        let mut depth = 0usize;
        while at < masked.len() {
            match masked[at] {
                b'[' => depth += 1,
                b']' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        at += 1;
                        break;
                    }
                }
                _ => {}
            }
            at += 1;
        }
    }
    if masked[at..].starts_with(b"pub") {
        at += 3;
        while at < masked.len() && masked[at].is_ascii_whitespace() {
            at += 1;
        }
        if masked.get(at) == Some(&b'(') {
            let mut depth = 0usize;
            while at < masked.len() {
                match masked[at] {
                    b'(' => depth += 1,
                    b')' => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            at += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                at += 1;
            }
            while at < masked.len() && masked[at].is_ascii_whitespace() {
                at += 1;
            }
        }
    }
    masked[at..].starts_with(b"mod") && masked.get(at + 3).is_some_and(|byte| byte.is_ascii_whitespace())
}

/// The `#[cfg(test)]` lines of one production file, 1-based.
///
/// The attribute may share its line with the item, so the search is over the
/// masked bytes, not over whole lines.
fn cfg_test_sites(path: &str, masked: &[u8]) -> Option<CfgTestSites> {
    let starts = line_starts(masked);
    let mut lines = Vec::new();
    let mut search = 0usize;
    while let Some(found) = find(&masked[search..], CFG_TEST.as_bytes()) {
        let at = search + found;
        search = at + CFG_TEST.len();
        lines.push(line_index(&starts, at));
    }
    (!lines.is_empty()).then(|| CfgTestSites {
        path: path.to_string(),
        lines,
    })
}

/// Every `#[allow(clippy::too_many_arguments)]` in one file.
fn allow_sites(path: &str, content: &str, masked: &[u8]) -> Vec<AllowSite> {
    const LINT: &str = "clippy::too_many_arguments";
    let mut sites = Vec::new();
    let mut search = 0usize;
    while let Some(offset) = find(&masked[search..], LINT.as_bytes()) {
        let at = search + offset;
        search = at + LINT.len();
        let Some(open) = rfind(&masked[..at], b"#[") else {
            continue;
        };
        if masked[open..at].contains(&b']') {
            continue;
        }
        let Some(close) = find(&masked[at..], b"]").map(|end| at + end) else {
            continue;
        };
        let attribute = &content[open..=close];
        let line = line_index(&line_starts(masked), open);
        let trailing = content[close + 1..].split('\n').next().unwrap_or_default().trim();
        let trailing = trailing.strip_prefix("//").unwrap_or_default();
        let above = preceding_comments(content, open);
        let tracked = rationale_is_tracked(&format!("{} {trailing} {above}", attribute_reason(attribute)));
        let name = annotated_function_at(content, line).unwrap_or_else(|| function_name_at(content, line));
        let function = match enclosing_owner(masked, content, open) {
            Some((start, owner)) => {
                let ordinal = impl_ordinal(masked, start);
                if ordinal > 1 {
                    format!("{owner}#{ordinal}::{name}")
                } else {
                    format!("{owner}::{name}")
                }
            }
            None => name,
        };
        sites.push(AllowSite {
            path: path.to_string(),
            line,
            function,
            tracked,
        });
    }
    sites
}

/// The function an attribute at `line` decorates: the first `fn` after it.
///
/// [`function_name_at`] resolves a clippy span, whose `async_trait` attribute
/// names the enclosing `impl` instead; an allow always sits directly above its
/// item, so the declaration comes first.
fn annotated_function_at(content: &str, line: usize) -> Option<String> {
    let lines: Vec<&str> = content.lines().collect();
    lines
        .iter()
        .skip(line.saturating_sub(1))
        .take(20)
        .find_map(|text| fn_name(text))
        .map(str::to_string)
}

/// The `impl` / `trait` header enclosing `at`, normalised to one line.
///
/// An item keyword must start its line, so a return-position `impl Trait` is
/// not mistaken for a block. The innermost (smallest-span) enclosing header
/// wins — a nested `impl` inside a macro body belongs to the inner one.
fn enclosing_owner(masked: &[u8], content: &str, at: usize) -> Option<(usize, String)> {
    let mut best: Option<(usize, usize, String)> = None;
    for keyword in [b"impl ".as_slice(), b"trait ".as_slice()] {
        let mut search = 0usize;
        while let Some(found) = find(&masked[search..], keyword) {
            let start = search + found;
            search = start + keyword.len();
            if start > 0 && is_identifier_byte(masked[start - 1]) {
                continue;
            }
            if !item_keyword_starts_line(masked, start) {
                continue;
            }
            let Some(brace) = find(&masked[start..], b"{").map(|offset| start + offset) else {
                continue;
            };
            let end = brace_end(masked, brace);
            if start < at && at < end {
                let span = end - start;
                let header = content[start..brace]
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                if best.as_ref().is_none_or(|(width, _, _)| span < *width) {
                    best = Some((span, start, header));
                }
            }
        }
    }
    best.map(|(_, start, header)| (start, header))
}

/// This header's ordinal among the identical headers in the file, 1-based.
///
/// Two `impl Foo` blocks in one file are two owners; without the ordinal, an
/// allow moved from one to the other would keep the same key.
fn impl_ordinal(masked: &[u8], header_start: usize) -> usize {
    let Some(brace) = find(&masked[header_start..], b"{").map(|offset| header_start + offset) else {
        return 1;
    };
    let header = trim(&masked[header_start..brace]);
    if header.is_empty() {
        return 1;
    }
    let mut ordinal = 1usize;
    let mut search = 0usize;
    while let Some(found) = find(&masked[search..], header) {
        let at = search + found;
        search = at + header.len();
        if at >= header_start {
            break;
        }
        if at > 0 && is_identifier_byte(masked[at - 1]) {
            continue;
        }
        if item_keyword_starts_line(masked, at) {
            ordinal += 1;
        }
    }
    ordinal
}

/// Whether only an item's own qualifiers (`pub`, `pub(crate)`, `unsafe`)
/// precede the keyword on its line.
fn item_keyword_starts_line(masked: &[u8], start: usize) -> bool {
    let line_start = masked[..start]
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |index| index + 1);
    let Ok(mut rest) = std::str::from_utf8(trim(&masked[line_start..start])) else {
        return false;
    };
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            return true;
        }
        if let Some(after) = strip_word(rest, "pub") {
            if let Some(inner) = after.strip_prefix('(') {
                let Some(close) = inner.find(')') else {
                    return false;
                };
                rest = &inner[close + 1..];
            } else {
                rest = after;
            }
        } else if let Some(after) = strip_word(rest, "unsafe") {
            rest = after;
        } else if let Some(after) = strip_word(rest, "default") {
            rest = after;
        } else {
            return false;
        }
    }
}

fn strip_word<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let rest = text.strip_prefix(word)?;
    if rest.chars().next().is_some_and(is_identifier_continue) {
        None
    } else {
        Some(rest)
    }
}

/// The contiguous `//` comment lines immediately above `at`, if any.
fn preceding_comments(content: &str, at: usize) -> String {
    let lines: Vec<&str> = content[..at].lines().collect();
    let mut comments = Vec::new();
    for line in lines.iter().rev() {
        let text = line.trim();
        if text.starts_with("//") {
            comments.push(text.trim_start_matches('/').trim());
        } else {
            break;
        }
    }
    comments.reverse();
    comments.join(" ")
}

/// The `reason = "…"` text of an `#[allow(…)]`, when it carries one.
fn attribute_reason(attribute: &str) -> &str {
    let Some(start) = attribute.find("reason") else {
        return "";
    };
    let rest = &attribute[start + "reason".len()..];
    let rest = rest.trim_start().strip_prefix('=').unwrap_or(rest);
    let rest = rest.trim_start();
    if let Some(raw) = rest.strip_prefix('r') {
        let hashes = raw.len() - raw.trim_start_matches('#').len();
        let Some(body) = raw[hashes..].strip_prefix('"') else {
            return "";
        };
        let closing = format!("\"{}", "#".repeat(hashes));
        return body.find(&closing).map(|end| &body[..end]).unwrap_or(body);
    }
    let Some(body) = rest.strip_prefix('"') else {
        return "";
    };
    // An escaped quote belongs to the reason, not to its end.
    let mut escaped = false;
    for (index, ch) in body.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' => return &body[..index],
            _ => {}
        }
    }
    body
}

/// A rationale names a tracking issue (`#123`, `#1013`) and says why in
/// something more than the issue number.
pub(crate) fn rationale_is_tracked(text: &str) -> bool {
    let mut chars = text.chars().peekable();
    let mut issue = false;
    while let Some(ch) = chars.next() {
        if ch == '#' && chars.peek().is_some_and(|next| next.is_ascii_digit()) {
            issue = true;
            while chars.peek().is_some_and(|next| next.is_ascii_digit()) {
                chars.next();
            }
        }
    }
    let prose: String = text
        .split(|ch: char| ch == '#' || !ch.is_alphanumeric())
        .filter(|word| !word.chars().all(|ch| ch.is_ascii_digit()))
        .collect::<Vec<_>>()
        .join("");
    issue && prose.chars().count() >= 10
}

/// Every `["tag"]` probe outside the card module.
///
/// A probe is code: a doc line spelling `["tag"]` in prose is not one. (A
/// probe assembled inside a string literal still counts — the guard is a text
/// guard and errs toward the allow-list, never toward silence.)
fn tag_probes(path: &str, content: &str, masked: &[u8]) -> Vec<TagProbe> {
    if path.starts_with(CARD_PREFIX) {
        return Vec::new();
    }
    let starts = line_starts(content.as_bytes());
    let mut probes = Vec::new();
    for (index, line) in content.lines().enumerate() {
        let base = starts.get(index).copied().unwrap_or_default();
        let mut search = 0usize;
        while let Some(found) = line[search..].find(TAG_PROBE) {
            let at = base + search + found;
            search += found + TAG_PROBE.len();
            // The opening bracket must be code: a comment or a string literal
            // is blanked in the masked copy, so prose never becomes a probe.
            if masked.get(at) != Some(&b'[') {
                continue;
            }
            probes.push(TagProbe {
                path: path.to_string(),
                line: index + 1,
                text: line.trim().to_string(),
            });
            break;
        }
    }
    probes
}

// ---------------------------------------------------------------------------
// Structural scanning helpers
// ---------------------------------------------------------------------------

/// `source` with comment text blanked and literal contents **kept**: the
/// fingerprint input. A comment or a reflow is not a semantic edit, but a
/// literal's content is.
fn comment_masked(source: &str) -> Vec<u8> {
    let src = source.as_bytes();
    let mut out = src.to_vec();
    let mut index = 0usize;
    while index < src.len() {
        match src[index] {
            b'/' if src.get(index + 1) == Some(&b'/') => {
                let start = index;
                while index < src.len() && src[index] != b'\n' {
                    index += 1;
                }
                blank(&mut out, start, index);
            }
            b'/' if src.get(index + 1) == Some(&b'*') => {
                let start = index;
                let mut depth = 1usize;
                index += 2;
                while index < src.len() && depth > 0 {
                    if src[index] == b'/' && src.get(index + 1) == Some(&b'*') {
                        depth += 1;
                        index += 2;
                    } else if src[index] == b'*' && src.get(index + 1) == Some(&b'/') {
                        depth -= 1;
                        index += 2;
                    } else {
                        index += 1;
                    }
                }
                blank(&mut out, start, index);
            }
            b'"' => index = string_end(src, index),
            b'\'' => index = char_literal_end(src, index).unwrap_or(index + 1),
            _ => {
                if let Some((_, _, end)) = raw_string(src, index) {
                    index = end;
                } else {
                    index += 1;
                }
            }
        }
    }
    out
}

/// The byte offsets at which each line starts.
fn line_starts(text: &[u8]) -> Vec<usize> {
    let mut starts = vec![0];
    for (index, byte) in text.iter().enumerate() {
        if *byte == b'\n' {
            starts.push(index + 1);
        }
    }
    starts
}

/// The 1-based line containing `offset`.
fn line_index(starts: &[usize], offset: usize) -> usize {
    starts.partition_point(|start| *start <= offset).max(1)
}

/// `source` with comment and literal text blanked to spaces, newlines kept.
///
/// Byte positions and line numbers survive the blanking, so the masked copy is
/// only ever used for structure (braces, item ends) — never as text.
fn masked(source: &str) -> Vec<u8> {
    let src = source.as_bytes();
    let mut out = src.to_vec();
    let mut index = 0usize;
    while index < src.len() {
        match src[index] {
            b'/' if src.get(index + 1) == Some(&b'/') => {
                let start = index;
                while index < src.len() && src[index] != b'\n' {
                    index += 1;
                }
                blank(&mut out, start, index);
            }
            b'/' if src.get(index + 1) == Some(&b'*') => {
                let start = index;
                let mut depth = 1usize;
                index += 2;
                while index < src.len() && depth > 0 {
                    if src[index] == b'/' && src.get(index + 1) == Some(&b'*') {
                        depth += 1;
                        index += 2;
                    } else if src[index] == b'*' && src.get(index + 1) == Some(&b'/') {
                        depth -= 1;
                        index += 2;
                    } else {
                        index += 1;
                    }
                }
                blank(&mut out, start, index);
            }
            b'"' => {
                let end = string_end(src, index);
                if end > index + 1 {
                    blank(&mut out, index + 1, end - 1);
                }
                index = end;
            }
            b'\'' => {
                if let Some(end) = char_literal_end(src, index) {
                    if end > index + 1 {
                        blank(&mut out, index + 1, end - 1);
                    }
                    index = end;
                } else {
                    index += 1;
                }
            }
            _ => {
                if let Some((content_start, content_end, end)) = raw_string(src, index) {
                    blank(&mut out, content_start, content_end);
                    index = end;
                } else {
                    index += 1;
                }
            }
        }
    }
    out
}

fn blank(out: &mut [u8], start: usize, end: usize) {
    let len = out.len();
    let (start, end) = (start.min(len), end.min(len));
    for byte in &mut out[start..end] {
        if *byte != b'\n' {
            *byte = b' ';
        }
    }
}

fn trim(mut text: &[u8]) -> &[u8] {
    while text.first().is_some_and(u8::is_ascii_whitespace) {
        text = &text[1..];
    }
    while text.last().is_some_and(u8::is_ascii_whitespace) {
        text = &text[..text.len() - 1];
    }
    text
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

fn rfind(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .rposition(|window| window == needle)
}

/// The byte just past the item introduced at `at` (after its attributes).
fn item_end(masked: &[u8], at: usize) -> usize {
    let mut index = at;
    loop {
        while index < masked.len() && masked[index].is_ascii_whitespace() {
            index += 1;
        }
        if masked.get(index) == Some(&b'#') {
            let mut open = index + 1;
            if masked.get(open) == Some(&b'!') {
                open += 1;
            }
            if masked.get(open) == Some(&b'[') {
                let mut depth = 0usize;
                while open < masked.len() {
                    match masked[open] {
                        b'[' => depth += 1,
                        b']' => {
                            depth -= 1;
                            if depth == 0 {
                                open += 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                    open += 1;
                }
                index = open;
                continue;
            }
        }
        break;
    }

    let mut depth = 0usize;
    while index < masked.len() {
        match masked[index] {
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth = depth.saturating_sub(1),
            b'{' if depth == 0 => return brace_end(masked, index),
            b';' | b',' if depth == 0 => return index + 1,
            _ => {}
        }
        index += 1;
    }
    masked.len()
}

fn brace_end(masked: &[u8], at: usize) -> usize {
    let mut depth = 0usize;
    let mut index = at;
    while index < masked.len() {
        match masked[index] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return index + 1;
                }
            }
            _ => {}
        }
        index += 1;
    }
    masked.len()
}

fn string_end(src: &[u8], at: usize) -> usize {
    let mut index = at + 1;
    while index < src.len() {
        match src[index] {
            b'\\' => index += 2,
            b'"' => return index + 1,
            _ => index += 1,
        }
    }
    index.min(src.len())
}

fn char_literal_end(src: &[u8], at: usize) -> Option<usize> {
    let first = *src.get(at + 1)?;
    if first == b'\'' {
        return None;
    }
    let body_end = if first != b'\\' {
        at + 1 + char_width(src, at + 1)
    } else {
        match *src.get(at + 2)? {
            b'x' => at + 5,
            b'u' => {
                let close = src[at + 3..].iter().position(|byte| *byte == b'}')?;
                at + 3 + close + 1
            }
            _ => at + 2 + char_width(src, at + 2),
        }
    };
    (src.get(body_end) == Some(&b'\'')).then_some(body_end + 1)
}

/// The UTF-8 width of the char starting at `at`.
fn char_width(src: &[u8], at: usize) -> usize {
    let byte = src.get(at).copied().unwrap_or_default();
    match byte {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    }
}

/// A raw string (`r"…"`, `r#"…"#`) at `at`: `(content_start, content_end, end)`.
fn raw_string(src: &[u8], at: usize) -> Option<(usize, usize, usize)> {
    let mut index = at;
    match src.get(index)? {
        b'r' => {}
        b'b' | b'c' if src.get(index + 1) == Some(&b'r') => index += 1,
        _ => return None,
    }
    if at > 0 && is_identifier_byte(src[at - 1]) {
        return None;
    }
    if src.get(index) != Some(&b'r') {
        return None;
    }
    index += 1;
    let mut hashes = 0usize;
    while src.get(index) == Some(&b'#') {
        hashes += 1;
        index += 1;
    }
    if src.get(index) != Some(&b'"') {
        return None;
    }
    let content_start = index + 1;
    let mut cursor = content_start;
    while cursor < src.len() {
        if src[cursor] == b'"' {
            let mut closing = cursor + 1;
            let mut counted = 0usize;
            while counted < hashes && src.get(closing) == Some(&b'#') {
                counted += 1;
                closing += 1;
            }
            if counted == hashes {
                return Some((content_start, cursor, closing));
            }
        }
        cursor += 1;
    }
    None
}

fn is_identifier_continue(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

#[cfg(test)]
mod tests {
    use super::*;

    fn baseline() -> Baseline {
        Baseline {
            version: BASELINE_VERSION,
            ..Baseline::default()
        }
    }

    fn score(path: &str, function: &str, metric: Metric, value: u64, body: &str) -> FunctionScore {
        FunctionScore {
            path: path.to_string(),
            function: function.to_string(),
            metric,
            value,
            line: 7,
            body: body.to_string(),
        }
    }

    fn fn_entry(path: &str, function: &str, metric: Metric, value: u64, body: &str) -> FunctionEntry {
        FunctionEntry {
            path: path.to_string(),
            function: function.to_string(),
            metric,
            value,
            body: body.to_string(),
        }
    }

    /// The functions counter: a key that is not in the baseline is a new
    /// offender, whatever its score.
    #[test]
    fn a_new_offender_fails_the_check() {
        let mut scan = Scan::default();
        scan.functions
            .push(score("src/bridge/x.rs", "big", Metric::TooManyLines, 120, "big"));
        let violations = check(&scan, &baseline());
        assert_eq!(violations.len(), 1, "{violations:?}");
        assert!(violations[0].contains("src/bridge/x.rs:7: big"));
        assert!(violations[0].contains("new offender"), "{violations:?}");
    }

    /// A known function that grows past its recorded score fails; at or under
    /// the recorded score passes (the ratchet only measures worse).
    #[test]
    fn a_worse_score_fails_the_check() {
        let mut base = baseline();
        base.functions.push(fn_entry(
            "src/bridge/x.rs",
            "big",
            Metric::TooManyLines,
            120,
            "big",
        ));

        let mut scan = Scan::default();
        scan.functions
            .push(score("src/bridge/x.rs", "big", Metric::TooManyLines, 121, "big"));
        let violations = check(&scan, &base);
        assert_eq!(violations.len(), 1, "{violations:?}");
        assert!(
            violations[0].contains("is worse than the baseline's 120"),
            "{violations:?}"
        );

        for value in [120, 90] {
            scan.functions[0].value = value;
            assert!(check(&scan, &base).is_empty(), "{value} is not worse");
        }
    }

    /// A rename keeps the body, so its score is unchanged: it is a move, not a
    /// new offender. A rename that also grew is still a new offender.
    #[test]
    fn a_rename_is_a_move_not_a_new_offender() {
        let mut base = baseline();
        base.functions.push(fn_entry(
            "src/bridge/x.rs",
            "old_name",
            Metric::TooManyLines,
            120,
            "same-body",
        ));

        let mut scan = Scan::default();
        scan.functions.push(score(
            "src/bridge/x.rs",
            "new_name",
            Metric::TooManyLines,
            120,
            "same-body",
        ));
        assert!(check(&scan, &base).is_empty(), "{:?}", check(&scan, &base));

        scan.functions[0].value = 140;
        assert_eq!(check(&scan, &base).len(), 1, "a rename that grew is new growth");
    }

    /// Moving a function to another file is the same move as a rename.
    #[test]
    fn a_file_move_is_a_move_not_a_new_offender() {
        let mut base = baseline();
        base.functions.push(fn_entry(
            "src/bridge/x.rs",
            "big",
            Metric::TooManyLines,
            120,
            "big",
        ));
        let mut scan = Scan::default();
        scan.functions
            .push(score("src/bridge/y.rs", "big", Metric::TooManyLines, 120, "big"));
        assert!(check(&scan, &base).is_empty());
    }

    /// An impl-attributed entry cannot tell which member it scores, so a
    /// replacement member at the same or a lower score must not inherit it.
    #[test]
    fn an_impl_entry_does_not_accept_a_replacement_member() {
        let mut base = baseline();
        base.functions.push(fn_entry(
            "src/bridge/x.rs",
            "impl T for S",
            Metric::TooManyLines,
            470,
            "old-members",
        ));

        let mut scan = Scan::default();
        scan.functions.push(score(
            "src/bridge/x.rs",
            "impl T for S",
            Metric::TooManyLines,
            400,
            "new-members",
        ));
        let violations = check(&scan, &base);
        assert_eq!(violations.len(), 1, "{violations:?}");
        assert!(violations[0].contains("impl-attributed entry"), "{violations:?}");

        // The same entry, same members, at or below the recorded score.
        scan.functions[0].value = 470;
        scan.functions[0].body = "old-members".to_string();
        assert!(check(&scan, &base).is_empty(), "{:?}", check(&scan, &base));
    }

    /// An equal score is not a move: deleting an offender in one file and
    /// adding an unrelated one in another is new growth, not a rename.
    #[test]
    fn an_equal_score_elsewhere_does_not_launder_a_new_offender() {
        let mut base = baseline();
        base.functions.push(fn_entry(
            "src/bridge/x.rs",
            "old",
            Metric::TooManyLines,
            120,
            "old-body",
        ));
        let mut scan = Scan::default();
        scan.functions.push(score(
            "src/bridge/y.rs",
            "new",
            Metric::TooManyLines,
            120,
            "new-body",
        ));
        assert_eq!(
            check(&scan, &base).len(),
            1,
            "unrelated equal scores do not pair: {:?}",
            check(&scan, &base)
        );
    }

    /// The same replacement inside one file is still new growth: only the body
    /// makes a rename a move.
    #[test]
    fn a_same_file_equal_score_replacement_is_a_new_offender() {
        let mut base = baseline();
        base.functions.push(fn_entry(
            "src/bridge/x.rs",
            "old",
            Metric::TooManyLines,
            120,
            "old-body",
        ));
        let mut scan = Scan::default();
        scan.functions.push(score(
            "src/bridge/x.rs",
            "new",
            Metric::TooManyLines,
            120,
            "new-body",
        ));
        assert_eq!(check(&scan, &base).len(), 1, "{:?}", check(&scan, &base));
    }

    /// Two equal-scored renames each pair with their own body.
    #[test]
    fn sibling_renames_with_equal_scores_each_pair() {
        let mut base = baseline();
        for (name, body) in [("a", "body-a"), ("b", "body-b")] {
            base.functions
                .push(fn_entry("src/bridge/x.rs", name, Metric::TooManyLines, 120, body));
        }
        let mut scan = Scan::default();
        for (name, body) in [("a2", "body-a"), ("b2", "body-b")] {
            scan.functions
                .push(score("src/bridge/x.rs", name, Metric::TooManyLines, 120, body));
        }
        assert!(check(&scan, &base).is_empty(), "{:?}", check(&scan, &base));
    }

    /// A body-less entry (a trait method declaration) never pairs: there is no
    /// fingerprint to prove the function is the same one.
    #[test]
    fn a_body_less_entry_does_not_pair() {
        let mut base = baseline();
        base.functions
            .push(fn_entry("src/bridge/x.rs", "old", Metric::TooManyLines, 120, ""));
        let mut scan = Scan::default();
        scan.functions
            .push(score("src/bridge/x.rs", "new", Metric::TooManyLines, 120, ""));
        assert_eq!(
            check(&scan, &base).len(),
            1,
            "an empty fingerprint proves nothing"
        );
    }

    fn allow_site(line: usize, tracked: bool) -> AllowSite {
        AllowSite {
            path: "src/bridge/x.rs".to_string(),
            line,
            function: "wide".to_string(),
            tracked,
        }
    }

    fn allow_entry(function: &str) -> AllowEntry {
        AllowEntry {
            path: "src/bridge/x.rs".to_string(),
            function: function.to_string(),
        }
    }

    /// A new `too_many_arguments` allow needs a reason and a tracking issue;
    /// a grandfathered one does not, and removing one is never a violation.
    #[test]
    fn a_new_allow_must_carry_a_reason_and_a_tracking_issue() {
        let mut scan = Scan::default();
        scan.allows.push(allow_site(42, false));
        let violations = check(&scan, &baseline());
        assert_eq!(violations.len(), 1, "{violations:?}");
        assert!(violations[0].contains("src/bridge/x.rs:42"), "{violations:?}");

        scan.allows[0].tracked = true;
        assert!(check(&scan, &baseline()).is_empty());

        let mut base = baseline();
        base.too_many_arguments.push(allow_entry("wide"));
        scan.allows[0].tracked = false;
        assert!(
            check(&scan, &base).is_empty(),
            "a baselined allow is grandfathered"
        );
    }

    /// Blessing a tree with two same-key sites records two slots, not one.
    #[test]
    fn blessing_keeps_a_duplicate_key_as_two_slots() {
        let scan = Scan {
            allows: vec![allow_site(10, false), allow_site(20, false)],
            ..Scan::default()
        };
        let next = Baseline::next(&scan, None).expect("a missing baseline seeds");
        assert_eq!(next.too_many_arguments.len(), 2);
        assert!(check(&scan, &next).is_empty(), "{:?}", check(&scan, &next));
    }

    /// A second untracked site under an already-used key is still new: the
    /// key's baseline count, not the key alone, is the allowance.
    #[test]
    fn a_duplicate_key_still_has_no_free_slot() {
        let mut base = baseline();
        base.too_many_arguments.push(allow_entry("impl A::wide"));

        let mut scan = Scan::default();
        scan.allows.push(AllowSite {
            path: "src/bridge/x.rs".to_string(),
            line: 10,
            function: "impl A::wide".to_string(),
            tracked: false,
        });
        assert!(check(&scan, &base).is_empty(), "the grandfathered site passes");

        scan.allows.push(AllowSite {
            path: "src/bridge/x.rs".to_string(),
            line: 20,
            function: "impl A::wide".to_string(),
            tracked: false,
        });
        assert_eq!(
            check(&scan, &base).len(),
            1,
            "a second untracked site under one key is new"
        );

        // The gate's case: the baselined site is tracked, the new one is not —
        // the key is still taken, so the duplicate fails either way.
        let mut tracked_base = baseline();
        tracked_base.too_many_arguments.push(allow_entry("impl A::wide"));
        let mut scan = Scan::default();
        scan.allows.push(AllowSite {
            path: "src/bridge/x.rs".to_string(),
            line: 10,
            function: "impl A::wide".to_string(),
            tracked: true,
        });
        assert!(check(&scan, &tracked_base).is_empty());
        scan.allows.push(AllowSite {
            path: "src/bridge/x.rs".to_string(),
            line: 20,
            function: "impl A::wide".to_string(),
            tracked: false,
        });
        let violations = check(&scan, &tracked_base);
        assert_eq!(violations.len(), 1, "{violations:?}");
        assert!(violations[0].contains("duplicate"), "{violations:?}");
    }

    /// The key is the site's identity, so a new allow cannot inherit a
    /// grandfathered slot — not by insertion order, and not by sharing the bare
    /// function name. Giving a grandfathered allow a reason frees nothing.
    #[test]
    fn a_new_allow_cannot_inherit_a_grandfathered_key() {
        let mut base = baseline();
        base.too_many_arguments.push(allow_entry("impl A::wide"));
        base.too_many_arguments.push(allow_entry("impl B::wide"));

        // A third site on the same bare name, a different owner.
        let mut scan = Scan::default();
        scan.allows.push(AllowSite {
            path: "src/bridge/x.rs".to_string(),
            line: 30,
            function: "impl C::wide".to_string(),
            tracked: false,
        });
        assert_eq!(check(&scan, &base).len(), 1, "a new owner is a new key");

        // Giving a baselined site a reason does not let a new untracked one in.
        let mut scan = Scan {
            allows: vec![
                AllowSite {
                    path: "src/bridge/x.rs".to_string(),
                    line: 10,
                    function: "impl A::wide".to_string(),
                    tracked: true,
                },
                AllowSite {
                    path: "src/bridge/x.rs".to_string(),
                    line: 20,
                    function: "impl B::wide".to_string(),
                    tracked: false,
                },
                AllowSite {
                    path: "src/bridge/x.rs".to_string(),
                    line: 30,
                    function: "impl C::wide".to_string(),
                    tracked: false,
                },
            ],
            ..Scan::default()
        };
        let violations = check(&scan, &base);
        assert_eq!(violations.len(), 1, "{violations:?}");
        assert!(violations[0].contains("impl C::wide"), "{violations:?}");

        // A tracked new allow is allowed.
        scan.allows[2].tracked = true;
        assert!(check(&scan, &base).is_empty(), "{:?}", check(&scan, &base));
    }

    /// The rationale check is the rule's phrasing, not a vibe: an issue ref on
    /// its own is not a reason, and prose without one does not track.
    #[test]
    fn a_rationale_needs_both_prose_and_an_issue() {
        assert!(rationale_is_tracked("the trait's whole context #1013"));
        assert!(rationale_is_tracked("the click context #1"));
        assert!(!rationale_is_tracked("the trait's whole context"));
        assert!(!rationale_is_tracked("#1013"));
        assert!(!rationale_is_tracked("fix #1013"));
    }

    /// Two `impl Foo` blocks in one file are two owners: moving an allow from
    /// one to the other is a different key, so it cannot inherit a slot.
    #[test]
    fn two_impl_blocks_are_distinct_allow_owners() {
        let content = "\
impl Foo {
    #[allow(clippy::too_many_arguments)]
    fn wide(a: u8) {}
}
impl Foo {
    #[allow(clippy::too_many_arguments)]
    fn wide(a: u8) {}
}
";
        let masked = masked(content);
        let sites = allow_sites("src/bridge/x.rs", content, &masked);
        let keys: Vec<&str> = sites.iter().map(|site| site.function.as_str()).collect();
        assert_eq!(keys, ["impl Foo::wide", "impl Foo#2::wide"]);

        let mut base = baseline();
        base.too_many_arguments.push(allow_entry("impl Foo::wide"));
        let mut scan = Scan::default();
        scan.allows.push(AllowSite {
            path: "src/bridge/x.rs".to_string(),
            line: 6,
            function: "impl Foo#2::wide".to_string(),
            tracked: false,
        });
        assert_eq!(
            check(&scan, &base).len(),
            1,
            "a moved allow is a new key: {:?}",
            check(&scan, &base)
        );
    }

    /// Two same-named methods in one file are distinct sites: the key carries
    /// the owner, so neither can stand in for the other.
    #[test]
    fn allow_sites_are_keyed_by_their_owner() {
        let content = "\
impl Handles {
    #[allow(clippy::too_many_arguments)]
    fn new(a: u8) {}
}

impl Other {
    #[allow(clippy::too_many_arguments)] // the click context #1234
    fn new(a: u8) {}
}
";
        let masked = masked(content);
        let sites = allow_sites("src/bridge/x.rs", content, &masked);
        let keys: Vec<&str> = sites.iter().map(|site| site.function.as_str()).collect();
        assert_eq!(keys, ["impl Handles::new", "impl Other::new"], "{sites:?}");
        assert!(sites[1].tracked);
    }

    /// Both spellings of the rationale are read: the trailing comment and
    /// `reason = "…"`, and the annotated function is the one below.
    #[test]
    fn allow_sites_read_the_reason_and_the_tracking_issue() {
        let content = r#"#[allow(clippy::too_many_arguments, reason = "the click context #1013")]
fn a(x: u8) {}

#[allow(clippy::too_many_arguments)] // the dispatcher carries the request facts #1013
fn b(x: u8) {}

#[allow(clippy::too_many_arguments)]
fn c(x: u8) {}
"#;
        let masked = masked(content);
        let sites = allow_sites("src/bridge/x.rs", content, &masked);
        let tracked: Vec<bool> = sites.iter().map(|site| site.tracked).collect();
        assert_eq!(tracked, vec![true, true, false], "{sites:?}");
        let names: Vec<&str> = sites.iter().map(|site| site.function.as_str()).collect();
        assert_eq!(names, ["a", "b", "c"]);
    }

    /// A `["tag"]` probe outside the card module must be on the baseline's
    /// allow-list; a new line fails, even beside an allowed one.
    #[test]
    fn a_new_tag_probe_fails_the_check() {
        let probe = |line, text: &str| TagProbe {
            path: "src/bridge/x.rs".to_string(),
            line,
            text: text.to_string(),
        };
        let mut base = baseline();
        base.tag_probes.push(TagProbeEntry {
            path: "src/bridge/x.rs".to_string(),
            lines: vec!["element[\"tag\"] == \"img\"".to_string()],
        });

        let mut scan = Scan::default();
        scan.tag_probes.push(probe(10, "element[\"tag\"] == \"img\""));
        assert!(check(&scan, &base).is_empty());

        scan.tag_probes.push(probe(20, "panel[\"tag\"] == \"hr\""));
        let violations = check(&scan, &base);
        assert_eq!(violations.len(), 1, "{violations:?}");
        assert!(violations[0].contains("src/bridge/x.rs:20"), "{violations:?}");
    }

    /// The card module owns the probes; the guard does not look inside it.
    #[test]
    fn tag_probes_inside_the_card_module_are_free() {
        let content = "assert_eq!(element[\"tag\"], \"markdown\");\n";
        assert!(tag_probes("src/feishu/card/session.rs", content, &masked(content)).is_empty());
        assert_eq!(tag_probes("src/bridge/x.rs", content, &masked(content)).len(), 1);
    }

    /// Prose is not a probe.
    #[test]
    fn a_doc_comment_spelling_a_tag_probe_is_not_a_probe() {
        let content = "/// Probes `element[\"tag\"]` indirectly.\nlet tag = element[\"tag\"];\n";
        assert_eq!(tag_probes("src/bridge/x.rs", content, &masked(content)).len(), 1);
    }

    /// File size: a new file may not cross the cap, and a baselined file gets
    /// exactly the 10% headroom the contract grants.
    #[test]
    fn file_size_is_a_cap_for_new_files_and_headroom_for_baselined_ones() {
        let file = |lines| FileSize {
            path: "src/bridge/x.rs".to_string(),
            lines,
        };
        let mut scan = Scan::default();

        scan.files.push(file(FILE_LINES_LIMIT));
        assert!(check(&scan, &baseline()).is_empty(), "at the cap is allowed");
        scan.files[0].lines = FILE_LINES_LIMIT + 1;
        assert_eq!(check(&scan, &baseline()).len(), 1, "over the cap fails");

        let mut base = baseline();
        base.files.push(FileEntry {
            path: "src/bridge/x.rs".to_string(),
            lines: 10_000,
        });
        scan.files[0].lines = 11_000;
        assert!(check(&scan, &base).is_empty(), "10% is the headroom");
        scan.files[0].lines = 11_001;
        assert_eq!(check(&scan, &base).len(), 1, "past the headroom fails");
    }

    /// A new file over the comment budget fails.
    #[test]
    fn a_new_file_over_the_comment_budget_fails() {
        let mut scan = Scan::default();
        scan.comment_ratios.push(CommentRatio {
            path: "src/bridge/x.rs".to_string(),
            comments: 36,
            lines: 100,
        });
        let violations = check(&scan, &baseline());
        assert_eq!(violations.len(), 1, "{violations:?}");
        assert!(violations[0].contains("comment_ratio"), "{violations:?}");
        assert!(violations[0].contains("36.0%"), "{violations:?}");
    }

    /// A new file under the comment budget passes without an entry.
    #[test]
    fn a_new_file_under_the_comment_budget_passes() {
        let mut scan = Scan::default();
        scan.comment_ratios.push(CommentRatio {
            path: "src/bridge/x.rs".to_string(),
            comments: 34,
            lines: 100,
        });
        assert!(check(&scan, &baseline()).is_empty());
        assert!(
            Baseline::next(&scan, None)
                .expect("a fresh baseline seeds")
                .comment_ratio
                .is_empty()
        );
    }

    /// The budget is a ceiling: exactly 35% passes.
    #[test]
    fn a_new_file_at_exactly_the_comment_budget_passes() {
        let mut scan = Scan::default();
        scan.comment_ratios.push(CommentRatio {
            path: "src/bridge/x.rs".to_string(),
            comments: 35,
            lines: 100,
        });
        assert!(check(&scan, &baseline()).is_empty());
    }

    /// The passing report names the measured counter and the over-budget count.
    #[test]
    fn the_passing_report_names_the_comment_counter() {
        let mut scan = Scan::default();
        scan.comment_ratios.push(CommentRatio {
            path: "src/bridge/x.rs".to_string(),
            comments: 40,
            lines: 100,
        });
        let report = comment_report(&scan);
        assert!(
            report.contains("40 comment lines of 100 production lines (40.0%)"),
            "{report}"
        );
        assert!(report.contains("1 file(s) over the 35% budget"), "{report}");
    }

    /// A baselined file may not raise its share by one comment line, while
    /// production code may grow under it.
    #[test]
    fn a_baselined_comment_ratio_only_moves_down() {
        let mut base = baseline();
        base.comment_ratio.push(CommentRatioEntry {
            path: "src/bridge/x.rs".to_string(),
            comments: 40,
            lines: 100,
        });
        let mut scan = Scan::default();
        scan.comment_ratios.push(CommentRatio {
            path: "src/bridge/x.rs".to_string(),
            comments: 40,
            lines: 100,
        });
        assert!(check(&scan, &base).is_empty(), "the seeded ratio is the ceiling");

        scan.comment_ratios[0].comments = 41;
        assert_eq!(check(&scan, &base).len(), 1, "one more comment line fails");

        scan.comment_ratios[0].comments = 40;
        scan.comment_ratios[0].lines = 120;
        assert!(check(&scan, &base).is_empty(), "production may grow under it");
    }

    /// A baselined file that drops under the budget keeps its entry: the bless
    /// lowers the ceiling to the new ratio instead of unbaselining the file.
    #[test]
    fn a_baselined_file_that_drops_below_the_budget_keeps_its_ceiling() {
        let mut base = baseline();
        base.comment_ratio.push(CommentRatioEntry {
            path: "src/bridge/x.rs".to_string(),
            comments: 40,
            lines: 100,
        });
        let mut scan = Scan::default();
        scan.comment_ratios.push(CommentRatio {
            path: "src/bridge/x.rs".to_string(),
            comments: 30,
            lines: 100,
        });
        let next = Baseline::next(&scan, Some(&base)).expect("the drop blesses");
        assert_eq!(next.comment_ratio.len(), 1, "the entry survives the drop");
        assert_eq!(next.comment_ratio[0].comments, 30);

        scan.comment_ratios[0].comments = 33;
        let violations = check(&scan, &next);
        assert_eq!(
            violations.len(),
            1,
            "33% would pass as a new file, so only the kept entry can fail it"
        );
        assert!(violations[0].contains("comment_ratio"), "{violations:?}");
    }

    /// A baselined file whose production region is empty keeps its last
    /// non-empty ceiling; restoring at 34% must not pass as a new file.
    #[test]
    fn a_baselined_file_with_no_production_lines_keeps_its_ceiling() {
        let mut base = baseline();
        base.comment_ratio.push(CommentRatioEntry {
            path: "src/bridge/x.rs".to_string(),
            comments: 30,
            lines: 100,
        });
        let mut scan = Scan::default();
        scan.comment_ratios.push(CommentRatio {
            path: "src/bridge/x.rs".to_string(),
            comments: 0,
            lines: 0,
        });
        let next = Baseline::next(&scan, Some(&base)).expect("the empty region blesses");
        assert_eq!(next.comment_ratio.len(), 1, "the last ceiling is carried");
        assert_eq!(next.comment_ratio[0].comments, 30);
        assert_eq!(next.comment_ratio[0].lines, 100);

        scan.comment_ratios[0] = CommentRatio {
            path: "src/bridge/x.rs".to_string(),
            comments: 34,
            lines: 100,
        };
        assert_eq!(
            check(&scan, &next).len(),
            1,
            "34% is under 35% but above the carried 30% ceiling"
        );
    }

    /// A `#[cfg(test)] mod` inside a macro's tokens is not the file's test
    /// module: the later production code and comments stay in the region.
    #[test]
    fn a_cfg_test_module_inside_a_macro_does_not_end_the_production_region() {
        let content = "\
fn production() {}

macro_rules! keep_tokens {
    () => {
        #[cfg(test)]
        mod marker {}
    };
}

// production comment
fn more() {}

#[cfg(test)]
mod tests {}
";
        let (comments, lines) = comment_ratio_parts(content, &masked(content));
        assert_eq!(lines, 12, "the real test module, not the macro, is the cut");
        assert_eq!(comments, 1, "the production comment after the macro counts");
    }

    /// A raw-identifier `macro_rules!` name (`r#async`) still marks its token
    /// tree as a macro, so its `#[cfg(test)] mod` is not the cut.
    #[test]
    fn a_raw_identifier_macro_name_is_still_a_macro() {
        let content = "\
macro_rules! r#async {
    () => {
        #[cfg(test)]
        mod marker {}
    };
}

fn production() {}

#[cfg(test)]
mod tests {}
";
        let (comments, lines) = comment_ratio_parts(content, &masked(content));
        assert_eq!(lines, 9, "the trailing test module is the cut, not the macro");
        assert_eq!(comments, 0);
    }

    /// A unicode macro name (`macro_rules! π`) still marks its token tree as a
    /// macro, so its `#[cfg(test)] mod` is not the cut.
    #[test]
    fn a_unicode_macro_name_is_still_a_macro() {
        let content = "\
macro_rules! π {
    () => {
        #[cfg(test)]
        mod marker {}
    };
}

fn production() {}

#[cfg(test)]
mod tests {}
";
        let (comments, lines) = comment_ratio_parts(content, &masked(content));
        assert_eq!(lines, 9, "the trailing test module is the cut, not the macro");
        assert_eq!(comments, 0);
    }

    /// A unicode macro name that starts with `mod` (`modé!`) is not the `mod`
    /// keyword, so it does not end the production region.
    #[test]
    fn a_unicode_macro_name_after_the_mod_prefix_is_not_a_module() {
        let content = "\
fn production() {}

#[cfg(test)]
modé!();

// after the macro
fn more() {}
";
        let (comments, lines) = comment_ratio_parts(content, &masked(content));
        assert_eq!(lines, 7, "no test module here, so the whole file is production");
        assert_eq!(comments, 1);
    }

    /// `!{ … }` is a unary block, not a macro: a `#[cfg(test)] mod` inside it
    /// is a real module and ends the region.
    #[test]
    fn unary_not_before_a_block_still_exposes_its_test_module() {
        let content = "\
fn production() {}

fn value() -> bool {
    let _b = !{
        #[cfg(test)]
        mod tests {}
        false
    };
    true
}

// tail
fn more() {}
";
        assert_eq!(
            test_module_start(&masked(content)),
            Some(4),
            "the module inside the block is the cut"
        );
    }

    /// `--bless` records a lower comment ratio and refuses a higher one.
    #[test]
    fn blessing_lowers_a_comment_ratio_and_refuses_a_higher_one() {
        let mut base = baseline();
        base.comment_ratio.push(CommentRatioEntry {
            path: "src/bridge/x.rs".to_string(),
            comments: 45,
            lines: 100,
        });
        let mut scan = Scan::default();
        scan.comment_ratios.push(CommentRatio {
            path: "src/bridge/x.rs".to_string(),
            comments: 40,
            lines: 100,
        });
        let next = Baseline::next(&scan, Some(&base)).expect("a lower ratio blesses");
        assert_eq!(next.comment_ratio[0].comments, 40);
        assert_eq!(next.comment_ratio[0].lines, 100);

        scan.comment_ratios[0].comments = 46;
        let refused = Baseline::next(&scan, Some(&base)).expect_err("a higher ratio is refused");
        assert!(refused[0].contains("comment_ratio"), "{refused:?}");
    }

    /// A version-1 baseline predates the counter; a bless seeds it from the
    /// tree instead of refusing every file over the budget.
    #[test]
    fn a_version_1_baseline_seeds_the_comment_ratio() {
        let mut base = baseline();
        base.version = 1;
        let mut scan = Scan::default();
        scan.comment_ratios.push(CommentRatio {
            path: "src/bridge/x.rs".to_string(),
            comments: 90,
            lines: 100,
        });
        let next = Baseline::next(&scan, Some(&base)).expect("seeding is not a raise");
        assert_eq!(next.version, BASELINE_VERSION);
        assert_eq!(next.comment_ratio.len(), 1);
    }

    /// An early item-level `#[cfg(test)]` helper is test code, but it does not
    /// end the production region; only a `#[cfg(test)] mod` does.
    #[test]
    fn an_item_level_cfg_test_helper_does_not_end_the_production_region() {
        let content = "\
//! module doc

fn production() {}

#[cfg(test)]
fn helper() {}

// after the helper
fn more() {}

#[cfg(test)]
mod tests {
    // test comment
}
";
        let (comments, lines) = comment_ratio_parts(content, &masked(content));
        assert_eq!(lines, 10, "everything before the test module is production");
        assert_eq!(comments, 2, "the module doc and the outer inline comment");
    }

    /// `cfg(test)` is counted per file: one more than the baseline fails, and
    /// the violation names the new site.
    #[test]
    fn a_new_cfg_test_site_fails_the_check() {
        let mut base = baseline();
        base.cfg_test.push(CfgTestEntry {
            path: "src/bridge/x.rs".to_string(),
            count: 2,
        });

        let mut scan = Scan::default();
        scan.cfg_test.push(CfgTestSites {
            path: "src/bridge/x.rs".to_string(),
            lines: vec![10, 20, 30],
        });
        let violations = check(&scan, &base);
        assert_eq!(violations.len(), 1, "{violations:?}");
        assert!(violations[0].contains("src/bridge/x.rs:30"), "{violations:?}");

        scan.cfg_test[0].lines.pop();
        assert!(check(&scan, &base).is_empty());
    }

    /// `--bless` records a lower score and a removal; it refuses a worse one.
    #[test]
    fn blessing_lowers_the_baseline_and_refuses_a_worse_one() {
        let mut base = baseline();
        base.functions.push(fn_entry(
            "src/bridge/x.rs",
            "big",
            Metric::TooManyLines,
            120,
            "big",
        ));

        let mut scan = Scan::default();
        scan.functions
            .push(score("src/bridge/x.rs", "big", Metric::TooManyLines, 118, "big"));
        let next = Baseline::next(&scan, Some(&base)).expect("a lower score blesses");
        assert_eq!(next.functions[0].value, 118);

        scan.functions.clear();
        let next = Baseline::next(&scan, Some(&base)).expect("a removal blesses");
        assert!(next.functions.is_empty(), "the fixed entry is dropped");

        scan.functions
            .push(score("src/bridge/x.rs", "big", Metric::TooManyLines, 130, "big"));
        let refused = Baseline::next(&scan, Some(&base)).expect_err("a worse score is refused");
        assert_eq!(refused.len(), 1);
        assert!(refused[0].contains("is worse"));
    }

    /// A bless inside the 10% headroom records the new size only when it is
    /// lower: growth is never baked in as the next floor.
    #[test]
    fn blessing_never_raises_a_recorded_file_size() {
        let mut base = baseline();
        base.files.push(FileEntry {
            path: "src/bridge/x.rs".to_string(),
            lines: 10_000,
        });

        let mut scan = Scan::default();
        scan.files.push(FileSize {
            path: "src/bridge/x.rs".to_string(),
            lines: 10_500,
        });
        let next = Baseline::next(&scan, Some(&base)).expect("growth inside headroom blesses");
        assert_eq!(next.files[0].lines, 10_000, "the floor does not move up");

        scan.files[0].lines = 9_000;
        let next = Baseline::next(&scan, Some(&base)).expect("a shrink blesses");
        assert_eq!(next.files[0].lines, 9_000);
    }

    /// Seeding is the one mode that takes the tree as it is: today's 88
    /// offenders, 68 allows and 41 probes cannot be violations of themselves.
    #[test]
    fn seeding_writes_the_tree_as_it_is() {
        let mut scan = Scan::default();
        scan.functions
            .push(score("src/bridge/x.rs", "big", Metric::TooManyLines, 140, "big"));
        scan.allows.push(AllowSite {
            path: "src/bridge/x.rs".to_string(),
            line: 1,
            function: "wide".to_string(),
            tracked: false,
        });
        let next = Baseline::next(&scan, None).expect("a missing baseline seeds");
        assert_eq!(next.functions.len(), 1);
        assert_eq!(next.too_many_arguments.len(), 1);
    }

    /// One clippy diagnostic per line, filtered to the two complexity lints;
    /// cargo's build records on the same stream are not diagnostics.
    #[test]
    fn clippy_json_yields_the_two_complexity_lints() {
        let json = r#"
{"reason":"compiler-artifact","target":{"name":"cola"}}
{"reason":"compiler-message","message":{"code":{"code":"clippy::cognitive_complexity"},"message":"the function has a cognitive complexity of (162/25)","spans":[{"is_primary":true,"file_name":"src/bridge/command.rs","line_start":1594,"text":[{"text":"fn handle_command("}]}]}}
{"reason":"compiler-message","message":{"code":{"code":"clippy::too_many_lines"},"message":"this function has too many lines (934/100)","spans":[{"is_primary":true,"file_name":"src/bridge/command.rs","line_start":1594,"text":[{"text":"fn handle_command("}]}]}}
{"reason":"compiler-message","message":{"code":{"code":"clippy::needless_return"},"message":"unneeded `return` statement","spans":[]}}
not json at all
"#;
        let diagnostics = parse_clippy(json).expect("the stream parses");
        assert_eq!(
            diagnostics,
            vec![
                RawDiagnostic {
                    path: "src/bridge/command.rs".to_string(),
                    line: 1594,
                    metric: Metric::CognitiveComplexity,
                    value: 162,
                },
                RawDiagnostic {
                    path: "src/bridge/command.rs".to_string(),
                    line: 1594,
                    metric: Metric::TooManyLines,
                    value: 934,
                },
            ]
        );
    }

    /// The body fingerprint is whitespace- and comment-insensitive, and changes
    /// with the code — a literal's content is code, so changing it counts.
    #[test]
    fn the_body_fingerprint_tracks_the_code_not_the_format() {
        let base = "fn big() -> u8 {\n    // a comment\n    let x = helper(1);\n    x\n}\n";
        let reflowed = "fn big() -> u8 { let x = helper(1); /* another note */ x }\n";
        let edited = "fn big() -> u8 { let x = helper(2); x }\n";
        assert_eq!(body_fingerprint(base, 1), body_fingerprint(reflowed, 1));
        assert_ne!(body_fingerprint(base, 1), body_fingerprint(edited, 1));
        assert_eq!(body_fingerprint(base, 1).len(), 16);

        // A literal is not blanked for the fingerprint, so a same-shape
        // function that only changes its string is a different function.
        let hello = "fn big() { let s = \"hello\"; }\n";
        let world = "fn big() { let s = \"world\"; }\n";
        assert_ne!(body_fingerprint(hello, 1), body_fingerprint(world, 1));

        let declaration = "trait T {\n    fn wide(a: u8, b: u8);\n}\n";
        assert!(body_fingerprint(declaration, 2).is_empty());
    }

    /// The guard is only a guard if CI and the pre-push hook run it.
    #[test]
    fn the_guard_is_wired_into_ci_and_the_hook() {
        let root = crate::repo_root();
        for file in [".github/workflows/ci.yml", "lefthook.yml"] {
            let text = std::fs::read_to_string(root.join(file)).expect("the wiring file exists");
            assert!(
                text.contains("cargo xtask check-structure"),
                "{file} must run `cargo xtask check-structure`"
            );
        }
    }

    /// The function name comes from the declaration line, and `async_trait`
    /// (whose generated methods re-parent their spans onto the attribute) is
    /// named after the `impl` it decorates.
    #[test]
    fn the_function_name_follows_the_span() {
        let content = "\
fn head() {}

    pub(crate) async fn send_projected_successor(
        a: u8,
    ) -> u8 {
        0
    }
";
        assert_eq!(function_name_at(content, 3), "send_projected_successor");
        assert_eq!(function_name_at(content, 1), "head");

        let async_trait = "\
pub struct PermissionKind;

#[async_trait::async_trait]
impl RequestKind for PermissionKind {
    fn label(&self) -> &'static str {
        \"\"
    }
}
";
        assert_eq!(
            function_name_at(async_trait, 3),
            "impl RequestKind for PermissionKind"
        );
    }

    /// Production lines are the lines outside `#[cfg(test)]` items — and only
    /// the code, never a doc comment that merely spells the attribute.
    #[test]
    fn production_lines_exclude_cfg_test_items() {
        let content = "\
//! A doc comment that mentions `#[cfg(test)]` is prose.

fn production() {
    let fixture = \"mod tests { #[cfg(test)] }\";
    let _ = fixture;
}

#[cfg(test)]
use super::fixture::Thing;

#[cfg(test)]
pub(super) fn helper() -> u8 {
    1
}

#[cfg(test)]
mod tests {
    #[test]
    fn works() {
        assert_eq!(1, 1);
    }
}
";
        // The function above the first attribute: 5 lines, the blank line, and
        // the doc line — 7 in total. Everything from the first `#[cfg(test)]`
        // to the end is test-only.
        assert_eq!(production_lines(content), 9);
    }

    /// A `cfg(test)` on a struct field ends at its comma, not at the next
    /// brace: the surrounding production code stays counted.
    #[test]
    fn a_cfg_test_field_does_not_swallow_its_neighbours() {
        let content = "\
struct Turn {
    #[cfg(test)]
    scripted_message: Option<i64>,
    live: u64,
}
";
        assert_eq!(production_lines(content), 3);
    }

    /// A module a parent declares `#[cfg(test)]` is test surface, wherever it
    /// lives: a test module file is not a production file.
    #[test]
    fn a_cfg_test_module_file_is_test_surface() {
        assert!(declares_cfg_test_module("#[cfg(test)]\nmod live;\n", "live"));
        assert!(declares_cfg_test_module(
            "pub(crate) mod threads;\n#[cfg(test)]\npub(crate) mod test_server;\n",
            "test_server"
        ));
        // The attribute may ride the declaration line.
        assert!(declares_cfg_test_module("#[cfg(test)] mod inline;\n", "inline"));
        assert!(!declares_cfg_test_module("mod live;\n", "live"));
        assert!(!declares_cfg_test_module("#[cfg(test)]\nmod live;\n", "lively"));
        assert!(!declares_cfg_test_module("// #[cfg(test)]\nmod live;\n", "live"));

        let sources = vec![source_scan::SourceFile {
            path: "src/x/mod.rs".to_string(),
            content: "#[cfg(test)]\nmod tests;\nmod real;\n#[cfg(test)]\nmod live;\n".to_string(),
        }];
        assert!(!is_production_path("src/x/tests.rs", &sources));
        assert!(is_production_path("src/x/real.rs", &sources));
        assert!(!is_production_path("src/x/tests/one.rs", &sources));
        // A directory module (`x/live/mod.rs`) is declared as `mod live;` in
        // its parent, and its children inherit the gate.
        assert!(!is_production_path("src/x/live/mod.rs", &sources));
        assert!(!is_production_path("src/x/live/provider.rs", &sources));

        // A crate-root module is declared in `main.rs`, not in a `mod.rs`.
        let crate_root = vec![source_scan::SourceFile {
            path: "src/main.rs".to_string(),
            content: "mod logging;\n#[cfg(test)]\nmod test_http;\n".to_string(),
        }];
        assert!(!is_production_path("src/test_http.rs", &crate_root));
        assert!(is_production_path("src/logging.rs", &crate_root));
    }

    /// `pub`/`unsafe` qualifiers do not hide the owner.
    #[test]
    fn a_qualified_trait_or_impl_still_owns_its_method() {
        let content = "\
pub trait Strategy {
    #[allow(clippy::too_many_arguments)]
    fn prompt(a: u8) {}
}
unsafe impl Send for Thing {
    #[allow(clippy::too_many_arguments)]
    fn send(a: u8) {}
}
";
        let masked = masked(content);
        let sites = allow_sites("src/opencode/strategy.rs", content, &masked);
        let keys: Vec<&str> = sites.iter().map(|site| site.function.as_str()).collect();
        assert_eq!(keys, ["trait Strategy::prompt", "impl Send for Thing::send"]);
    }

    /// A one-line `#[cfg(test)] fn helper()` is a site too, and the item it
    /// guards is test-only.
    #[test]
    fn a_one_line_cfg_test_item_is_counted_and_excluded() {
        let content = "fn production() -> u8 {\n    1\n}\n\n#[cfg(test)] fn helper() -> u8 { 1 }\n";
        let masked = masked(content);
        let sites = cfg_test_sites("src/bridge/x.rs", &masked).expect("one site");
        assert_eq!(sites.lines, vec![5]);
        assert_eq!(production_lines(content), 4);
    }

    /// A probe in a comment is prose; only code counts.
    #[test]
    fn a_probe_in_a_comment_is_not_a_probe() {
        let content = "let tag = element[\"tag\"];\nlet x = 1; // probes [\"tag\"] elsewhere\n";
        let probes = tag_probes("src/bridge/x.rs", content, &masked(content));
        assert_eq!(probes.len(), 1, "{probes:?}");
        assert_eq!(probes[0].line, 1);
    }

    /// A reason may escape a quote; the parser cannot stop at it.
    #[test]
    fn a_reason_may_escape_a_quote() {
        let attribute = r#"#[allow(clippy::too_many_arguments, reason = "the \"click\" context #1013")]"#;
        assert_eq!(attribute_reason(attribute), r#"the \"click\" context #1013"#);
        assert!(rationale_is_tracked(attribute_reason(attribute)));
    }

    /// An impl-attributed entry is fingerprinted by its long members' *bodies*:
    /// a rename keeps it, a replacement changes it, and a short member does not
    /// move it.
    #[test]
    fn an_impl_entry_is_fingerprinted_by_its_long_members() {
        fn impl_source(name: &str, line: &str, extra: &str) -> String {
            let mut text = String::from("#[async_trait]\nimpl T for S {\n");
            text.push_str(&format!("    async fn {name}(&self) {{\n"));
            for _ in 0..110 {
                text.push_str(&format!("        {line}\n"));
            }
            text.push_str("    }\n");
            text.push_str(extra);
            text.push_str("}\n");
            text
        }

        let base = body_fingerprint(&impl_source("first", "x += 1;", ""), 1);
        assert_eq!(base.len(), 16);
        assert_eq!(
            body_fingerprint(&impl_source("renamed", "x += 1;", ""), 1),
            base,
            "a rename keeps the body's fingerprint"
        );
        assert_ne!(
            body_fingerprint(&impl_source("other", "y += 2;", ""), 1),
            base,
            "a replacement member is a different entry"
        );
        assert_eq!(
            body_fingerprint(&impl_source("first", "x += 1;", "    fn short(&self) {}\n"), 1),
            base,
            "a short member does not join the set"
        );
    }

    /// The thresholds the baseline was measured with are pinned.
    #[test]
    fn the_clippy_thresholds_are_pinned() {
        let text =
            std::fs::read_to_string(crate::repo_root().join("clippy.toml")).expect("clippy.toml exists");
        assert!(text.contains("cognitive-complexity-threshold = 25"), "{text}");
        assert!(
            text.contains(&format!("too-many-lines-threshold = {TOO_MANY_LINES_THRESHOLD}")),
            "{text}"
        );
    }

    /// The scan reports a cfg(test) site only for the attribute itself.
    #[test]
    fn cfg_test_sites_ignore_doc_prose() {
        let content = "\
/// Read through `#[cfg(test)]` `set_cursor`.\n#[cfg(test)]\nfn helper() {}\n";
        let masked = masked(content);
        let sites = cfg_test_sites("src/bridge/x.rs", &masked).expect("one site");
        assert_eq!(sites.lines, vec![2]);
    }

    /// The committed baseline matches the tree's text counters (functions need
    /// clippy, so they are the command's job; the rest is checked here).
    #[test]
    fn the_committed_baseline_matches_the_tree() {
        let root = crate::repo_root();
        let scan = scan_sources(&root).expect("the tree is readable");
        assert!(
            scan.comment_ratios
                .iter()
                .any(|ratio| ratio.path == "src/bridge/turn/state.rs" && ratio.comments > 0),
            "the scan must measure comment ratios for production files"
        );
        let text = std::fs::read_to_string(root.join(BASELINE_REL)).expect("the baseline exists");
        let baseline: Baseline = serde_json::from_str(&text).expect("the baseline parses");
        let violations = check(&scan, &baseline);
        assert!(
            violations.is_empty(),
            "the committed baseline drifted from the tree; run `cargo xtask check-structure \
             --bless` only for a lower tree:\n{}",
            violations.join("\n")
        );
    }
}
