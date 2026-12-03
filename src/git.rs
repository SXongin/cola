//! Best-effort git state capture for the Turn Footer (ADR-0019).

/// The git state of a working directory, shown on the Turn Footer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitState {
    /// Current branch name; the short commit hash when detached.
    pub branch: Option<String>,
    /// The full commit hash at HEAD — the half the cheap mid-turn probe
    /// compares so a commit refreshes the footer too (#1219). Only set
    /// alongside `branch`.
    pub head: Option<String>,
    /// Working tree differs from HEAD, including untracked files.
    pub dirty: bool,
    /// The directory is a LINKED git worktree (#433): an extra checkout the
    /// main repository manages (`.git/worktrees/<name>`), not the main
    /// checkout and not a submodule. Only meaningful alongside a branch.
    pub worktree: bool,
}

/// HEAD as the cheap mid-turn probe reads it (#1219): the branch display the
/// footer shows, plus the full commit hash, and nothing that touches the index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadProbe {
    /// Same value [`GitState::branch`] carries — the branch name, or the short
    /// commit hash when detached.
    pub branch: String,
    /// The full commit hash at HEAD.
    pub head: String,
}

/// The project name — the basename of a working directory (e.g. "cola" for
/// `/root/workspace/dev/cola`).
pub fn project_name(dir: &str) -> Option<String> {
    std::path::Path::new(dir)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

/// Read the git state of `dir`: the current branch (or short commit hash when
/// detached) and whether the working tree is dirty. Strictly best effort — a
/// non-git directory or any git failure yields the default (no branch, clean)
/// so the card footer simply omits the git halves. The halves are omitted
/// together: an empty repo (no HEAD) has a succeeding `status --porcelain` but
/// a failing `rev-parse`, and a failed status read — indistinguishable from a
/// clean tree at the `git()` level — yields no state at all, so a turn-end
/// refresh keeps the start capture instead of clearing its ⚠ as if clean.
pub async fn read_state(dir: &str) -> GitState {
    let Some(probe) = probe_head(dir).await else {
        return GitState::default();
    };
    match status_dirty(dir).await {
        Some(dirty) => GitState {
            branch: Some(probe.branch),
            head: Some(probe.head),
            dirty,
            worktree: linked_worktree(dir).await,
        },
        None => GitState::default(),
    }
}

/// The cheap half of [`read_state`] (#1219): the branch display and the HEAD
/// commit, read with `rev-parse` only. It never runs `status`, so a mid-turn
/// poll cannot scan the worktree or take git's index lock; callers compare it
/// against the footer's last full snapshot and pay for `status` only when it
/// moved. `None` when the directory has no git HEAD (non-git, or an empty
/// repository), matching `read_state`'s no-state result.
pub async fn probe_head(dir: &str) -> Option<HeadProbe> {
    let branch = match git(dir, &["rev-parse", "--abbrev-ref", "HEAD"]).await? {
        branch if branch != "HEAD" => branch,
        _ => git(dir, &["rev-parse", "--short", "HEAD"]).await?,
    };
    let head = git(dir, &["rev-parse", "HEAD"]).await?;
    Some(HeadProbe { branch, head })
}

/// Whether `dir` is a LINKED worktree (#433): its `--git-dir` points into the
/// main repository's `.git/worktrees/<name>` while `--git-common-dir` stays at
/// the main `.git`. A main checkout resolves both to the same directory, but
/// git prints the paths relative to `dir` — a subdirectory of a main checkout
/// yields `/repo/.git` vs `../.git` — so both are resolved against `dir`
/// before comparing. A submodule (its `.git` file redirects into
/// `.git/modules/<name>`) resolves both to the same directory too, so
/// submodules are not flagged.
async fn linked_worktree(dir: &str) -> bool {
    let Some(paths) = git(dir, &["rev-parse", "--git-dir", "--git-common-dir"]).await else {
        return false;
    };
    let mut lines = paths.lines();
    match (lines.next(), lines.next()) {
        (Some(git_dir), Some(common_dir)) => {
            resolve_git_path(dir, git_dir) != resolve_git_path(dir, common_dir)
        }
        _ => false,
    }
}

/// Resolve one of `git rev-parse`'s relative-to-`dir` paths into an absolute
/// one, canonicalized so `.`/`..` spellings and symlinks compare equal. The
/// path exists whenever git printed it; when canonicalization fails anyway,
/// the joined path still normalizes the common cases.
fn resolve_git_path(dir: &str, path: &str) -> std::path::PathBuf {
    let joined = if std::path::Path::new(path).is_absolute() {
        std::path::PathBuf::from(path)
    } else {
        std::path::Path::new(dir).join(path)
    };
    std::fs::canonicalize(&joined).unwrap_or(joined)
}

/// `git status --porcelain`: `Some(true)` when the working tree has changes,
/// `Some(false)` when the command succeeded with no output (clean), `None`
/// when git is unavailable or the command failed. `git()` cannot be reused
/// here — it maps a clean tree and a failed command to the same `None`.
async fn status_dirty(dir: &str) -> Option<bool> {
    let out = tokio::process::Command::new("git")
        .args(["-C", dir, "status", "--porcelain"])
        // A dropped read (the dirty fan-out's deadline) must not leave a git
        // child behind: `output()` only waits, it does not kill.
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(!String::from_utf8_lossy(&out.stdout).trim().is_empty())
}

/// Run a git command in `dir`; returns trimmed stdout, or None when git is
/// unavailable, the command fails, or the output is empty (a clean status).
async fn git(dir: &str, args: &[&str]) -> Option<String> {
    let text = git_capture(dir, args).await.ok()?;
    if text.is_empty() { None } else { Some(text) }
}

/// One checkout `git worktree list --porcelain` reports (ADR-0088).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeEntry {
    /// Absolute path to the checkout.
    pub path: String,
    /// The checked-out branch without `refs/heads/`; `None` for a detached
    /// HEAD (a worktree OpenCode's own API creates is always detached).
    pub branch: Option<String>,
    /// The repository's main checkout — porcelain lists it first — rather
    /// than a linked worktree.
    pub main: bool,
}

/// What a worktree-creating command produced (ADR-0088, ADR-0095).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedWorktree {
    pub path: String,
    pub branch: String,
    /// Whether the configured root is covered by the primary checkout's
    /// `.gitignore`. `false` means the main checkout starts reading dirty, and
    /// the command's reply carries a reminder — cola never edits the
    /// user's `.gitignore` (ADR-0088).
    pub root_ignored: bool,
}

/// A worktree failure whose `Display` is the line the user reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeError(String);

impl WorktreeError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl std::fmt::Display for WorktreeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for WorktreeError {}

/// Strip Windows' verbatim (`\\?\`) prefix from a canonicalized path.
/// `std::fs::canonicalize` returns one on Windows, and git rejects those paths
/// for `worktree add` (`could not create leading directories … Invalid
/// argument`); the card and the session store should also carry a path a user
/// can recognise.
pub(crate) fn plain_path(path: std::path::PathBuf) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{rest}").into();
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return rest.into();
        }
    }
    path
}

/// The parent directory of a project's worktrees, resolved against the
/// repository's **primary checkout** (ADR-0088): the session's own directory
/// may itself be a linked worktree, and nesting a worktree inside one is never
/// the intent.
pub async fn worktree_root(
    dir: &str,
    configured: &std::path::Path,
) -> Result<std::path::PathBuf, WorktreeError> {
    if configured.is_absolute() {
        return Ok(configured.to_path_buf());
    }
    let common = git_capture(dir, &["rev-parse", "--git-common-dir"])
        .await
        .map_err(|_| WorktreeError::new(format!("目录 `{dir}` 不是 git 仓库")))?;
    if common.trim().is_empty() {
        return Err(WorktreeError::new(format!("目录 `{dir}` 不是 git 仓库")));
    }
    let common = resolve_git_path(dir, common.trim());
    // A normal repository (main checkout or linked worktree) keeps its common
    // dir at `<primary>/.git`, so the parent is the primary checkout. A
    // submodule's common dir is `<super>/.git/modules/<name>` — its parent is
    // git metadata, not a checkout — so fall back to the working tree's own
    // top level there.
    if common.file_name().is_some_and(|name| name == ".git")
        && let Some(primary) = common.parent()
    {
        return Ok(plain_path(primary.to_path_buf()).join(configured));
    }
    let top = git_capture(dir, &["rev-parse", "--show-toplevel"])
        .await
        .map_err(|_| WorktreeError::new(format!("目录 `{dir}` 不是 git 仓库")))?;
    let top = plain_path(resolve_git_path(dir, top.trim()));
    Ok(top.join(configured))
}

/// List every checkout of the repository containing `dir`, main checkout
/// included (ADR-0088). A non-git directory, or a git failure, is an error the
/// command answers with text instead of an empty card.
pub async fn list_worktrees(dir: &str) -> Result<Vec<WorktreeEntry>, WorktreeError> {
    let inside = git_capture(dir, &["rev-parse", "--is-inside-work-tree"])
        .await
        .map(|out| out.trim() == "true")
        .unwrap_or(false);
    if !inside {
        return Err(WorktreeError::new(format!("目录 `{dir}` 不是 git 仓库")));
    }
    let text = git_capture(dir, &["worktree", "list", "--porcelain"])
        .await
        .map_err(|error| WorktreeError::new(format!("读取 worktree 失败：{error}")))?;
    Ok(parse_worktree_porcelain(&text))
}

/// Parse `git worktree list --porcelain`: blank-line-separated blocks of
/// `worktree <path>`, `HEAD <sha>`, `branch refs/heads/<name>`, `bare`,
/// `detached`, `locked`/`prunable` lines. The first block is the main checkout.
fn parse_worktree_porcelain(text: &str) -> Vec<WorktreeEntry> {
    let mut entries: Vec<WorktreeEntry> = Vec::new();
    let mut current: Option<WorktreeEntry> = None;
    for line in text.lines() {
        if line.is_empty() {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            continue;
        }
        if let Some(path) = line.strip_prefix("worktree ") {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            current = Some(WorktreeEntry {
                path: path.to_string(),
                branch: None,
                main: entries.is_empty(),
            });
        } else if let Some(branch) = line.strip_prefix("branch refs/heads/")
            && let Some(entry) = current.as_mut()
        {
            entry.branch = Some(branch.to_string());
        }
    }
    if let Some(entry) = current {
        entries.push(entry);
    }
    entries
}

/// The slug a worktree name becomes (ADR-0088): trim, lowercase,
/// whitespace/underscore to `-`, collapse repeats, trim dashes and dots, then
/// validate. Chinese and other non-ASCII input is refused rather than
/// transliterated — a slug must stay typeable on another machine.
pub fn normalize_name(input: &str) -> Result<String, WorktreeError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(WorktreeError::new("名字不能为空"));
    }
    let mut slug = String::with_capacity(trimmed.len());
    let mut last_dash = false;
    for ch in trimmed.chars() {
        let mapped = if ch.is_ascii_alphanumeric() {
            ch.to_ascii_lowercase()
        } else if ch.is_whitespace() || ch == '_' || ch == '-' {
            '-'
        } else if ch == '.' {
            '.'
        } else {
            return Err(WorktreeError::new(format!(
                "名字 `{trimmed}` 只能包含英文、数字、`.`、`-`、`_`（例如 `user-guide`）"
            )));
        };
        if mapped == '-' {
            if last_dash {
                continue;
            }
            last_dash = true;
        } else {
            last_dash = false;
        }
        slug.push(mapped);
    }
    let slug = slug.trim_matches(['-', '.']).to_string();
    if slug.is_empty() || slug.contains("..") {
        return Err(WorktreeError::new(format!(
            "名字 `{trimmed}` 规范化后为空或包含 `..`；请用英文/数字命名，例如 `user-guide`"
        )));
    }
    if slug.len() > 40 {
        return Err(WorktreeError::new(format!(
            "名字太长（{} 个字符，最多 40）；请缩短后再试",
            slug.len()
        )));
    }
    // `refs/heads/wt/a.lock` is not a valid ref: git rejects any component
    // ending in `.lock`. Check it here so the user hears it at command time,
    // not from `git worktree add` (ADR-0095).
    if slug.to_ascii_lowercase().ends_with(".lock") {
        return Err(WorktreeError::new(format!(
            "名字 `{trimmed}` 不能以 `.lock` 结尾（git 分支名不允许）"
        )));
    }
    Ok(slug)
}

/// Best-effort slug from arbitrary text — a session title, not a typed name./// Lowercases ASCII alphanumerics, turns every other run into `-`, trims and
/// caps at 40 characters. `None` when nothing usable remains (a Chinese-only
/// title), so the caller can fall back to a deterministic token. Unlike
/// [`normalize_name`] this never refuses: the value was not typed by the user,
/// so punctuation must not turn into an error (ADR-0095).
pub fn derive_slug(input: &str) -> Option<String> {
    let mut slug = String::with_capacity(input.len());
    let mut word = false;
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            if slug.len() >= 40 {
                break;
            }
            slug.push(ch.to_ascii_lowercase());
            word = true;
        } else if word {
            slug.push('-');
            word = false;
        }
    }
    let slug = slug.trim_matches('-').to_string();
    (!slug.is_empty()).then_some(slug)
}

/// Normalize a worktree branch name (ADR-0095): one or more `/`-separated
/// components, each the same strict slug as a directory name. The **last**
/// component is the checkout directory; the whole value is the branch. No
/// `wt/` prefix is added — the caller writes the repository's own
/// `<type>/<slug>` shape when it wants one.
pub fn normalize_branch(input: &str) -> Result<(String, String), WorktreeError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(WorktreeError::new("分支名不能为空"));
    }
    let mut parts: Vec<String> = Vec::new();
    for part in trimmed.split('/') {
        if part.trim().is_empty() {
            return Err(WorktreeError::new(format!(
                "分支名 `{trimmed}` 不能有空的路径段（例如 `feat/` 或 `feat//x`）"
            )));
        }
        parts.push(normalize_name(part)?);
    }
    let branch = parts.join("/");
    if branch.len() > 80 {
        return Err(WorktreeError::new(format!(
            "分支名太长（{} 个字符，最多 80）；请缩短后再试",
            branch.len()
        )));
    }
    let directory = parts.last().cloned().unwrap_or_default();
    Ok((branch, directory))
}

/// The command-time precondition check (ADR-0095): a source that is not a
/// non-bare git work tree is refused before any pending is written.
pub async fn ensure_creatable(dir: &str) -> Result<(), WorktreeError> {
    // Check bare first, so a bare repository gets its own reason instead of
    // the generic "not a work tree" (a bare repo reports false for
    // `--is-inside-work-tree`).
    let bare = git_capture(dir, &["rev-parse", "--is-bare-repository"])
        .await
        .map(|out| out.trim() == "true")
        .unwrap_or(false);
    if bare {
        return Err(WorktreeError::new("这是 bare 仓库，不能创建 worktree"));
    }
    let inside = git_capture(dir, &["rev-parse", "--is-inside-work-tree"])
        .await
        .map(|out| out.trim() == "true")
        .unwrap_or(false);
    if !inside {
        return Err(WorktreeError::new(format!("目录 `{dir}` 不是 git 仓库")));
    }
    Ok(())
}

/// Resolve the integration ref a new worktree starts from (ADR-0088,
/// ADR-0095): the configured `[worktree] base`, else `origin/HEAD` →
/// `origin/main` → `origin/master` → `main` → `master`. Returns the ref that
/// resolved and its commit SHA. A configured ref that does not resolve is an
/// error naming it — a typo must never silently fall through to another
/// branch. The caller stores the SHA, so a ref that moves later cannot change
/// what the pending cover promised.
pub async fn resolve_base(dir: &str, configured: Option<&str>) -> Result<(String, String), WorktreeError> {
    let configured = configured.map(str::trim).filter(|base| !base.is_empty());
    let mut candidates: Vec<String> = Vec::new();
    if let Some(base) = configured {
        candidates.push(base.to_string());
    } else {
        // `origin/HEAD` is a symbolic ref; its short target is more
        // informative on the cover, and the alias itself covers an origin
        // whose HEAD is set but whose target does not resolve as a branch.
        if let Ok(target) = git_capture(dir, &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"]).await
            && !target.trim().is_empty()
        {
            candidates.push(target.trim().to_string());
        }
        for candidate in ["origin/HEAD", "origin/main", "origin/master", "main", "master"] {
            if !candidates.iter().any(|known| known == candidate) {
                candidates.push(candidate.to_string());
            }
        }
    }
    for candidate in &candidates {
        let spec = format!("{candidate}^{{commit}}");
        if let Ok(sha) = git_capture(dir, &["rev-parse", "--verify", "--quiet", &spec]).await {
            let sha = sha.trim().to_string();
            if !sha.is_empty() {
                return Ok((candidate.clone(), sha));
            }
        }
    }
    if let Some(base) = configured {
        return Err(WorktreeError::new(format!(
            "找不到 base `{base}`；请用 `--base <ref>` 指定一个存在的提交"
        )));
    }
    Err(WorktreeError::new(
        "找不到集成分支（origin/HEAD、origin/main、origin/master、main、master 都不存在）；请用 `--base <ref>` 指定起点",
    ))
}

/// Create a worktree for `name` under `root` (a path relative to the primary
/// checkout or absolute) from `base` (default `HEAD`) and return what was
/// made (ADR-0088, ADR-0095). An existing directory gets a `-2`… suffix; a
/// supplied branch keeps its exact name while the directory may be suffixed.
/// With no branch, the historical `wt/<name>` is used. An existing branch no
/// checkout holds is attached (only at the requested base), while a
/// checked-out one is refused with git's own reason.
pub async fn create_worktree(
    dir: &str,
    root: &std::path::Path,
    name: &str,
    branch: Option<&str>,
    base: Option<&str>,
) -> Result<CreatedWorktree, WorktreeError> {
    let slug = normalize_name(name)?;
    let bare = git_capture(dir, &["rev-parse", "--is-bare-repository"])
        .await
        .map(|out| out.trim() == "true")
        .unwrap_or(false);
    if bare {
        return Err(WorktreeError::new("这是 bare 仓库，不能创建 worktree"));
    }
    let root = worktree_root(dir, root).await?;
    std::fs::create_dir_all(&root)
        .map_err(|error| WorktreeError::new(format!("无法创建目录 `{}`：{error}", root.display())))?;

    let mut candidate = slug.clone();
    let mut suffix = 1;
    let mut directory = root.join(&candidate);
    while directory.exists() {
        suffix += 1;
        if suffix > 10 {
            return Err(WorktreeError::new(format!(
                "目录 `{}` 及随后的 9 个后缀都已存在",
                root.join(slug).display()
            )));
        }
        candidate = format!("{slug}-{suffix}");
        directory = root.join(&candidate);
    }
    let branch = match branch {
        Some(branch) => normalize_branch(branch)?.0,
        None => format!("wt/{candidate}"),
    };
    let directory_text = directory.to_string_lossy().to_string();

    let branch_exists = git_capture(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .await
    .is_ok();
    if branch_exists {
        let held = list_worktrees(dir)
            .await?
            .into_iter()
            .find(|entry| entry.branch.as_deref() == Some(branch.as_str()));
        if let Some(held) = held {
            return Err(WorktreeError::new(format!(
                "分支 `{branch}` 已在 `{}` 中检出；请换一个名字，或先在那里处理",
                held.path
            )));
        }
        // ADR-0095: the command fixed a base SHA, and the cover promised it.
        // Attaching an existing branch that starts somewhere else would build
        // a different commit than advertised; refuse instead.
        if let Some(base) = base {
            let tip = git_capture(dir, &["rev-parse", &format!("refs/heads/{branch}")])
                .await
                .map_err(|error| WorktreeError::new(format!("读取分支 `{branch}` 失败：{error}")))?;
            if tip.trim() != base {
                let short = |sha: &str| sha.get(..7).unwrap_or(sha).to_string();
                return Err(WorktreeError::new(format!(
                    "分支 `{branch}` 已存在，起点是 `{}`，不是请求的 `{}`；请换一个 `--branch`，或先删除该分支",
                    short(tip.trim()),
                    short(base)
                )));
            }
        }
        git_capture(dir, &["worktree", "add", &directory_text, &branch])
            .await
            .map_err(|error| WorktreeError::new(format!("git worktree add 失败：{error}")))?;
    } else {
        let start = base.unwrap_or("HEAD");
        git_capture(dir, &["worktree", "add", "-b", &branch, &directory_text, start])
            .await
            .map_err(|error| WorktreeError::new(format!("git worktree add 失败：{error}")))?;
    }

    let root_ignored = root_is_ignored(dir, &root).await;
    Ok(CreatedWorktree {
        path: directory_text,
        branch,
        root_ignored,
    })
}

/// Whether `root` is ignored by the repository at `dir`. A root outside the
/// primary checkout cannot dirty it, so it counts as covered.
pub(crate) async fn root_is_ignored(dir: &str, root: &std::path::Path) -> bool {
    let Ok(common) = git_capture(dir, &["rev-parse", "--git-common-dir"]).await else {
        return true;
    };
    let common = resolve_git_path(dir, common.trim());
    let Some(primary) = common.parent() else {
        return true;
    };
    let Ok(relative) = root
        .canonicalize()
        .unwrap_or_else(|_| root.to_path_buf())
        .strip_prefix(primary.canonicalize().unwrap_or_else(|_| primary.to_path_buf()))
        .map(std::path::Path::to_path_buf)
    else {
        return true;
    };
    if relative.as_os_str().is_empty() {
        return true;
    }
    let output = tokio::process::Command::new("git")
        .args(["-C"])
        .arg(primary)
        .args(["check-ignore", "-q", "--"])
        .arg(&relative)
        .output()
        .await;
    // Exit 0 = ignored; exit 1 = not ignored; anything else (a git error) is
    // not evidence of a dirty main checkout, so it never warns.
    matches!(output, Ok(out) if out.status.code() == Some(0))
}

/// Run a git command and return its trimmed stdout, or the trimmed stderr as
/// the error text — the command layer needs git's own words for a refusal
/// (`branch is already checked out`), which [`git`] discards by design.
async fn git_capture(dir: &str, args: &[&str]) -> Result<String, String> {
    let out = tokio::process::Command::new("git")
        .args(["-C", dir])
        .args(args)
        // Same reason as `status_dirty`: a dropped future must not orphan git.
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|error| format!("git 无法执行：{error}"))?;
    let text = if out.status.success() {
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stderr = if stderr.is_empty() {
            format!("git 退出码 {}", out.status.code().unwrap_or(-1))
        } else {
            stderr
        };
        return Err(stderr);
    };
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::process::Command;

    fn run(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(["-C"])
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("cola-{}-{}", label, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn project_name_takes_basename() {
        assert_eq!(project_name("/root/workspace/dev/cola").as_deref(), Some("cola"));
        assert_eq!(project_name("").as_deref(), None);
        assert_eq!(project_name("repo/").as_deref(), Some("repo"));
    }

    #[tokio::test]
    async fn read_state_reads_branch_and_dirty() {
        let dir = temp_dir("git-test");
        run(&dir, &["init", "-b", "main"]);
        run(&dir, &["config", "user.email", "test@example.com"]);
        run(&dir, &["config", "user.name", "test"]);
        std::fs::write(dir.join("a.txt"), "hello").unwrap();
        run(&dir, &["add", "a.txt"]);
        run(&dir, &["commit", "-m", "init"]);

        let s = dir.to_string_lossy().to_string();
        let clean = read_state(&s).await;
        assert_eq!(clean.branch.as_deref(), Some("main"));
        assert!(
            clean.head.as_deref().is_some_and(|head| head.len() == 40),
            "a full snapshot carries the commit hash the mid-turn probe compares"
        );
        assert!(!clean.dirty);

        std::fs::write(dir.join("a.txt"), "changed").unwrap();
        let dirty = read_state(&s).await;
        assert!(dirty.dirty);

        std::fs::write(dir.join("untracked.txt"), "new").unwrap();
        let dirty2 = read_state(&s).await;
        assert!(dirty2.dirty, "untracked files count as dirty");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #1219: the cheap probe reads the same branch display the footer shows
    /// AND the full commit hash, so a mid-turn commit is detectable without a
    /// status read.
    #[tokio::test]
    async fn probe_head_reads_branch_and_commit() {
        let dir = temp_dir("git-probe");
        run(&dir, &["init", "-b", "main"]);
        run(&dir, &["config", "user.email", "test@example.com"]);
        run(&dir, &["config", "user.name", "test"]);
        std::fs::write(dir.join("a.txt"), "hello").unwrap();
        run(&dir, &["add", "a.txt"]);
        run(&dir, &["commit", "-m", "init"]);

        let s = dir.to_string_lossy().to_string();
        let main = probe_head(&s).await.expect("a repo with a commit has a HEAD");
        assert_eq!(main.branch, "main");
        assert_eq!(
            main.head.len(),
            40,
            "the full commit hash, not a display abbreviation"
        );

        // A new branch at a new commit: both halves move.
        run(&dir, &["switch", "-c", "feat/ai-work"]);
        std::fs::write(dir.join("b.txt"), "done").unwrap();
        run(&dir, &["add", "b.txt"]);
        run(&dir, &["commit", "-m", "work"]);
        let moved = probe_head(&s).await.expect("the new HEAD resolves");
        assert_eq!(moved.branch, "feat/ai-work");
        assert_ne!(moved.head, main.head, "the commit hash moved too");

        // Detached: the branch half is the short hash, like the footer.
        run(&dir, &["checkout", "--detach"]);
        let detached = probe_head(&s).await.expect("a detached HEAD resolves");
        assert!(
            detached.branch.len() >= 7,
            "detached shows a short sha: {}",
            detached.branch
        );
        assert_eq!(detached.head, moved.head, "the full hash is the same commit");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #1219: the poll path must not open the index. A named pipe as the index
    /// stalls `git status` on open — the full read's status half never
    /// resolves — while `git rev-parse` never touches it, so a probe that ever
    /// ran `status` would hang here too.
    #[cfg(unix)]
    #[tokio::test]
    async fn probe_head_never_opens_the_index() {
        let dir = temp_dir("git-probe-fifo");
        run(&dir, &["init", "-b", "main"]);
        run(&dir, &["config", "user.email", "test@example.com"]);
        run(&dir, &["config", "user.name", "test"]);
        std::fs::write(dir.join("a.txt"), "hello").unwrap();
        run(&dir, &["add", "a.txt"]);
        run(&dir, &["commit", "-m", "init"]);

        let index = dir.join(".git/index");
        std::fs::remove_file(&index).unwrap();
        let fifo = std::process::Command::new("mkfifo").arg(&index).status().unwrap();
        assert!(fifo.success(), "mkfifo the index file");

        let s = dir.to_string_lossy().to_string();
        let bound = std::time::Duration::from_millis(200);
        assert!(
            tokio::time::timeout(bound, read_state(&s)).await.is_err(),
            "the full read's status half must stall on the pipe"
        );
        let probe = tokio::time::timeout(bound, probe_head(&s))
            .await
            .expect("the cheap probe must not open the index")
            .expect("HEAD resolves without the index");
        assert_eq!(probe.branch, "main");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn detached_head_falls_back_to_short_sha() {
        let dir = temp_dir("git-detached");
        run(&dir, &["init", "-b", "main"]);
        run(&dir, &["config", "user.email", "test@example.com"]);
        run(&dir, &["config", "user.name", "test"]);
        std::fs::write(dir.join("a.txt"), "hello").unwrap();
        run(&dir, &["add", "a.txt"]);
        run(&dir, &["commit", "-m", "init"]);
        run(&dir, &["checkout", "--detach"]);

        let s = dir.to_string_lossy().to_string();
        let state = read_state(&s).await;
        assert!(
            state.branch.is_some(),
            "detached HEAD should fall back to short sha"
        );
        assert!(state.branch.as_deref().unwrap().len() >= 7);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #433: a linked worktree is flagged — `--git-dir` points into the main
    /// repository's `.git/worktrees/<name>` while `--git-common-dir` stays the
    /// main `.git`. A main checkout (toplevel or subdirectory, where git
    /// spells the two paths differently) and a submodule are not flagged.
    #[tokio::test]
    async fn read_state_flags_a_linked_worktree_only() {
        let main = temp_dir("git-wt-main");
        run(&main, &["init", "-b", "main"]);
        run(&main, &["config", "user.email", "test@example.com"]);
        run(&main, &["config", "user.name", "test"]);
        std::fs::write(main.join("a.txt"), "hello").unwrap();
        run(&main, &["add", "a.txt"]);
        run(&main, &["commit", "-m", "init"]);

        let root = read_state(&main.to_string_lossy()).await;
        assert!(!root.worktree, "a main checkout is not a worktree");
        assert_eq!(root.branch.as_deref(), Some("main"));

        // A subdirectory of the main checkout: git prints `--git-dir`
        // absolute and `--git-common-dir` relative to the cwd — two spellings
        // of one directory, so the raw strings must not be compared.
        let sub = main.join("sub");
        std::fs::create_dir(&sub).unwrap();
        let sub_state = read_state(&sub.to_string_lossy()).await;
        assert!(
            !sub_state.worktree,
            "a subdirectory of the main checkout is not a worktree"
        );

        // The linked worktree.
        let base = temp_dir("git-wt-base");
        let wt = base.join("zh-user-guide");
        run(&main, &["worktree", "add", "-b", "docs/zh", wt.to_str().unwrap()]);
        let wt_state = read_state(&wt.to_string_lossy()).await;
        assert!(wt_state.worktree, "a linked worktree is flagged");
        assert_eq!(wt_state.branch.as_deref(), Some("docs/zh"));

        // A submodule: its `.git` file redirects into `.git/modules/<name>`,
        // the same directory for both rev-parse outputs — not flagged.
        let sub_repo = temp_dir("git-wt-subrepo");
        run(&sub_repo, &["init", "-b", "main"]);
        run(&sub_repo, &["config", "user.email", "test@example.com"]);
        run(&sub_repo, &["config", "user.name", "test"]);
        std::fs::write(sub_repo.join("b.txt"), "hi").unwrap();
        run(&sub_repo, &["add", "b.txt"]);
        run(&sub_repo, &["commit", "-m", "init"]);
        run(
            &main,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                sub_repo.to_str().unwrap(),
                "mod",
            ],
        );
        let mod_state = read_state(&main.join("mod").to_string_lossy()).await;
        assert!(
            mod_state.branch.is_some(),
            "the submodule read resolves its branch"
        );
        assert!(!mod_state.worktree, "a submodule is not a worktree");

        let _ = std::fs::remove_dir_all(&main);
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&sub_repo);
    }

    #[tokio::test]
    async fn non_git_dir_is_default() {
        let dir = temp_dir("git-nongit");
        let s = dir.to_string_lossy().to_string();
        assert_eq!(read_state(&s).await, GitState::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An empty repo has no HEAD: `rev-parse` fails while `status --porcelain`
    /// succeeds. The dirty flag must not produce a lone ⚠ with no branch
    /// (ADR-0019: the halves are omitted together).
    #[tokio::test]
    async fn empty_repo_drops_dirty_without_branch() {
        let dir = temp_dir("git-empty");
        run(&dir, &["init", "-b", "main"]);
        std::fs::write(dir.join("untracked.txt"), "new").unwrap();

        let s = dir.to_string_lossy().to_string();
        assert_eq!(read_state(&s).await, GitState::default());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A failed `status --porcelain` must not be mistaken for a clean tree:
    /// with the index broken, `rev-parse` still resolves the branch but
    /// `status` fails — the read must yield no state, so a turn-end refresh
    /// keeps the start capture instead of clearing its ⚠ (ADR-0019).
    #[tokio::test]
    async fn failed_status_read_yields_no_state() {
        let dir = temp_dir("git-status-fail");
        run(&dir, &["init", "-b", "main"]);
        run(&dir, &["config", "user.email", "test@example.com"]);
        run(&dir, &["config", "user.name", "test"]);
        std::fs::write(dir.join("a.txt"), "hello").unwrap();
        run(&dir, &["add", "a.txt"]);
        run(&dir, &["commit", "-m", "init"]);

        // Break the index (a directory cannot be mapped as the index file):
        // `rev-parse` reads HEAD and succeeds, `status` fails.
        crate::bridge::test_support::break_git_index(&dir);

        let s = dir.to_string_lossy().to_string();
        assert_eq!(read_state(&s).await, GitState::default());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A committed repository with `user.name`/`user.email` configured — the
    /// base every worktree test needs.
    fn init_repo(label: &str) -> std::path::PathBuf {
        let dir = temp_dir(label);
        run(&dir, &["init", "-b", "main"]);
        run(&dir, &["config", "user.email", "test@example.com"]);
        run(&dir, &["config", "user.name", "test"]);
        std::fs::write(dir.join("a.txt"), "hello").unwrap();
        run(&dir, &["add", "a.txt"]);
        run(&dir, &["commit", "-m", "init"]);
        dir
    }

    #[test]
    fn normalize_name_lowercases_collapses_and_trims() {
        assert_eq!(normalize_name("  Fix  Login ").unwrap(), "fix-login");
        assert_eq!(normalize_name("fix_login").unwrap(), "fix-login");
        assert_eq!(normalize_name("a--b").unwrap(), "a-b");
        assert_eq!(normalize_name(".hidden.").unwrap(), "hidden");
        assert_eq!(normalize_name("v1.2").unwrap(), "v1.2");
    }

    #[test]
    fn normalize_name_refuses_chinese_and_long_names() {
        let chinese = normalize_name("用户指南").unwrap_err().to_string();
        assert!(chinese.contains("只能包含英文"), "{chinese}");
        let long = "a".repeat(41);
        assert!(normalize_name(&long).unwrap_err().to_string().contains("太长"));
        assert!(normalize_name("   ").is_err(), "an empty name is refused");
        let lock = normalize_name("a.lock").unwrap_err().to_string();
        assert!(lock.contains("`.lock`"), "{lock}");
    }

    /// The lenient slug is derived from a title, never refused (ADR-0095): a
    /// Chinese-only title has no usable ASCII slug, punctuation is dropped.
    #[test]
    fn derive_slug_is_lenient_and_ascii_only() {
        assert_eq!(derive_slug("Fix login!").as_deref(), Some("fix-login"));
        assert_eq!(derive_slug("  --Fix  login-- ").as_deref(), Some("fix-login"));
        assert_eq!(derive_slug("v1.2 release").as_deref(), Some("v1-2-release"));
        assert_eq!(derive_slug("修复登录"), None);
        assert_eq!(derive_slug("!!!"), None);
        let long = derive_slug(&"a".repeat(60)).unwrap();
        assert!(long.len() <= 40, "{long}");
    }

    /// `--branch` is the branch name; the last path component is the
    /// directory slug, and no `wt/` prefix is added (ADR-0095).
    #[test]
    fn normalize_branch_splits_the_directory_from_the_branch() {
        assert_eq!(
            normalize_branch("feat/fix-login").unwrap(),
            ("feat/fix-login".to_string(), "fix-login".to_string())
        );
        assert_eq!(
            normalize_branch("fix-login").unwrap(),
            ("fix-login".to_string(), "fix-login".to_string())
        );
        assert_eq!(
            normalize_branch("Fix/Login").unwrap(),
            ("fix/login".to_string(), "login".to_string())
        );
        for bad in ["", "feat/", "/fix", "feat//fix", "用户指南"] {
            assert!(normalize_branch(bad).is_err(), "{bad:?} should be refused");
        }
        let long = format!("{}/{}", "a".repeat(40), "b".repeat(40));
        assert!(
            normalize_branch(&long).is_err(),
            "the full branch is capped at 80 characters"
        );
    }

    /// A bare repository is refused by the command-time precondition check
    /// with its own reason (not the generic "not a work tree").
    #[tokio::test]
    async fn ensure_creatable_refuses_a_bare_repository() {
        let dir = temp_dir("git-wt-bare-check");
        run(&dir, &["init", "--bare"]);
        let s = dir.to_string_lossy().to_string();
        let error = ensure_creatable(&s).await.unwrap_err().to_string();
        assert!(error.contains("bare"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A repository with no integration line at all refuses the base ladder
    /// rather than guessing `HEAD`.
    #[tokio::test]
    async fn resolve_base_refuses_when_no_integration_line_exists() {
        let dir = temp_dir("git-wt-no-base");
        run(&dir, &["init", "-b", "trunk"]);
        let s = dir.to_string_lossy().to_string();
        let error = resolve_base(&s, None).await.unwrap_err().to_string();
        assert!(error.contains("找不到集成分支"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The ladder resolves the integration line, and an explicit configured
    /// base wins; an unresolvable configured base is a refusal, never a
    /// silent fall-through (ADR-0095).
    #[tokio::test]
    async fn resolve_base_ladder_and_configured_refusal() {
        let dir = init_repo("git-wt-base-ladder");
        let s = dir.to_string_lossy().to_string();
        let head = git_out(&dir, &["rev-parse", "HEAD"]);
        assert_eq!(
            resolve_base(&s, None).await.unwrap(),
            ("main".to_string(), head.clone())
        );
        assert_eq!(
            resolve_base(&s, Some("HEAD")).await.unwrap(),
            ("HEAD".to_string(), head)
        );
        let error = resolve_base(&s, Some("no-such-ref"))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("no-such-ref"), "{error}");
        assert!(error.contains("--base"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `worktree list` parses the main checkout first, then each linked one
    /// with its branch — and marks the main checkout so the card can label it.
    #[tokio::test]
    async fn worktree_list_marks_main_and_carries_branches() {
        let dir = init_repo("git-wt-list");
        let s = dir.to_string_lossy().to_string();
        let created = create_worktree(&s, Path::new(".worktrees"), "Feature One", None, None)
            .await
            .unwrap();
        assert_eq!(created.branch, "wt/feature-one");
        assert!(std::path::Path::new(&created.path).ends_with(".worktrees/feature-one"));
        assert!(!created.root_ignored, "no .gitignore, so the root is not covered");

        let entries = list_worktrees(&s).await.unwrap();
        assert_eq!(entries.len(), 2, "{entries:?}");
        assert!(entries[0].main, "the main checkout leads");
        assert_eq!(entries[0].branch.as_deref(), Some("main"));
        assert!(!entries[1].main);
        assert_eq!(entries[1].branch.as_deref(), Some("wt/feature-one"));
        assert!(std::path::Path::new(&entries[1].path).ends_with(".worktrees/feature-one"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The root resolves against the PRIMARY checkout even when the session is
    /// already inside a linked worktree (ADR-0088): never worktree-in-worktree.
    #[tokio::test]
    async fn worktree_root_resolves_against_the_primary_checkout() {
        let dir = init_repo("git-wt-root");
        let s = dir.to_string_lossy().to_string();
        let created = create_worktree(&s, Path::new(".worktrees"), "inside", None, None)
            .await
            .unwrap();

        let root = worktree_root(&created.path, Path::new(".worktrees"))
            .await
            .unwrap();
        assert_eq!(
            root,
            plain_path(std::fs::canonicalize(&dir).unwrap()).join(".worktrees"),
            "the root must not nest inside the linked worktree"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An existing directory gets the next free `-2` suffix, and the branch
    /// follows it, so the pair never disagrees.
    #[tokio::test]
    async fn worktree_create_suffixes_an_existing_directory() {
        let dir = init_repo("git-wt-suffix");
        let s = dir.to_string_lossy().to_string();
        std::fs::create_dir_all(dir.join(".worktrees").join("taken")).unwrap();

        let created = create_worktree(&s, Path::new(".worktrees"), "taken", None, None)
            .await
            .unwrap();
        assert!(
            std::path::Path::new(&created.path).ends_with(".worktrees/taken-2"),
            "{}",
            created.path
        );
        assert_eq!(created.branch, "wt/taken-2");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An existing branch that no checkout holds is attached: "open that
    /// branch in a new directory" is the natural intent (ADR-0088).
    #[tokio::test]
    async fn worktree_create_attaches_an_unheld_branch() {
        let dir = init_repo("git-wt-reuse");
        run(&dir, &["branch", "wt/reuse"]);
        let s = dir.to_string_lossy().to_string();

        let created = create_worktree(&s, Path::new(".worktrees"), "reuse", None, None)
            .await
            .unwrap();
        assert_eq!(created.branch, "wt/reuse");
        let inside = std::process::Command::new("git")
            .args(["-C", &created.path, "rev-parse", "--abbrev-ref", "HEAD"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&inside.stdout).trim(), "wt/reuse");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An existing branch is attached only when it starts at the requested
    /// base; a different tip is refused, because the command promised a SHA
    /// (ADR-0095).
    #[tokio::test]
    async fn worktree_create_refuses_an_existing_branch_at_a_different_base() {
        let dir = init_repo("git-wt-reuse-base");
        let first = git_out(&dir, &["rev-parse", "HEAD"]);
        std::fs::write(dir.join("b.txt"), "two").unwrap();
        run(&dir, &["add", "b.txt"]);
        run(&dir, &["commit", "-m", "second"]);
        let second = git_out(&dir, &["rev-parse", "HEAD"]);
        run(&dir, &["branch", "wt/reuse-base", &first]);
        let s = dir.to_string_lossy().to_string();

        let error = create_worktree(&s, Path::new(".worktrees"), "reuse-base", None, Some(&second))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("起点"), "{error}");
        assert!(error.contains(&first[..7]), "{error}");

        let created = create_worktree(&s, Path::new(".worktrees"), "reuse-base", None, Some(&first))
            .await
            .unwrap();
        assert_eq!(git_out(Path::new(&created.path), &["rev-parse", "HEAD"]), first);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An explicit branch is used verbatim (no `wt/` prefix), while the
    /// directory keeps the branch's last component. A directory collision
    /// suffixes only the directory; the user's branch name is not rewritten
    /// (ADR-0095).
    #[tokio::test]
    async fn worktree_create_uses_the_explicit_branch_and_suffixes_only_the_directory() {
        let dir = init_repo("git-wt-branch");
        std::fs::create_dir_all(dir.join(".worktrees/login")).unwrap();
        let s = dir.to_string_lossy().to_string();

        let created = create_worktree(&s, Path::new(".worktrees"), "login", Some("feat/login"), None)
            .await
            .unwrap();
        assert_eq!(created.branch, "feat/login");
        assert!(std::path::Path::new(&created.path).ends_with(".worktrees/login-2"));
        assert_eq!(
            git_out(Path::new(&created.path), &["rev-parse", "--abbrev-ref", "HEAD"]),
            "feat/login"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An explicit branch that already exists is attached at the requested
    /// base, exactly like the historical `wt/` fallback.
    #[tokio::test]
    async fn worktree_create_attaches_an_explicit_branch_at_the_base() {
        let dir = init_repo("git-wt-explicit-attach");
        run(&dir, &["branch", "feat/reuse"]);
        let head = git_out(&dir, &["rev-parse", "HEAD"]);
        let s = dir.to_string_lossy().to_string();

        let created = create_worktree(
            &s,
            Path::new(".worktrees"),
            "reuse",
            Some("feat/reuse"),
            Some(&head),
        )
        .await
        .unwrap();
        assert_eq!(created.branch, "feat/reuse");
        assert_eq!(
            git_out(Path::new(&created.path), &["rev-parse", "--abbrev-ref", "HEAD"]),
            "feat/reuse"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An explicit branch held by another checkout is refused, not silently
    /// replaced by a suffixed name.
    #[tokio::test]
    async fn worktree_create_refuses_an_explicit_held_branch() {
        let dir = init_repo("git-wt-explicit-held");
        run(&dir, &["branch", "feat/held"]);
        run(&dir, &["worktree", "add", ".worktrees/other", "feat/held"]);
        let s = dir.to_string_lossy().to_string();

        let error = create_worktree(&s, Path::new(".worktrees"), "held", Some("feat/held"), None)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("已在"), "{error}");
        assert!(error.contains("feat/held"), "{error}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The directory suffix ladder stops after nine retries.
    #[tokio::test]
    async fn worktree_create_refuses_more_than_ten_directory_collisions() {
        let dir = init_repo("git-wt-suffix-cap");
        std::fs::create_dir_all(dir.join(".worktrees/a")).unwrap();
        for suffix in 2..=10 {
            std::fs::create_dir_all(dir.join(format!(".worktrees/a-{suffix}"))).unwrap();
        }
        let s = dir.to_string_lossy().to_string();

        let error = create_worktree(&s, Path::new(".worktrees"), "a", None, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("9 个后缀"), "{error}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A branch already checked out somewhere is refused with git's own
    /// reason instead of a second checkout.
    #[tokio::test]
    async fn worktree_create_refuses_a_checked_out_branch() {
        let dir = init_repo("git-wt-held");
        run(&dir, &["branch", "wt/held"]);
        run(&dir, &["worktree", "add", ".worktrees/other", "wt/held"]);
        let s = dir.to_string_lossy().to_string();

        let error = create_worktree(&s, Path::new(".worktrees"), "held", None, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("已在"), "{error}");
        assert!(error.contains("wt/held"), "{error}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A non-git directory is an error the card turns into text, never an
    /// empty list.
    #[tokio::test]
    async fn worktree_list_refuses_a_non_git_directory() {
        let dir = temp_dir("git-wt-nongit");
        let s = dir.to_string_lossy().to_string();
        let error = list_worktrees(&s).await.unwrap_err().to_string();
        assert!(error.contains("不是 git 仓库"), "{error}");
        assert!(
            create_worktree(&s, Path::new(".worktrees"), "x", None, None)
                .await
                .is_err()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A root covered by `.gitignore` is reported as such, so the reply stays
    /// quiet; cola never edits the file itself.
    #[tokio::test]
    async fn worktree_create_reports_an_ignored_root() {
        let dir = init_repo("git-wt-ignored");
        std::fs::write(dir.join(".gitignore"), ".worktrees/\n").unwrap();
        run(&dir, &["add", ".gitignore"]);
        run(&dir, &["commit", "-m", "ignore"]);
        let s = dir.to_string_lossy().to_string();

        let created = create_worktree(&s, Path::new(".worktrees"), "quiet", None, None)
            .await
            .unwrap();
        assert!(created.root_ignored);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `git rev-parse …` in a test repository, trimmed.
    fn git_out(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-C"])
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// `--base` is the checkout's starting commit — not just a parsed word, so
    /// ignoring the flag would fail here.
    #[tokio::test]
    async fn worktree_create_starts_at_the_given_base() {
        let dir = init_repo("git-wt-startbase");
        let first = git_out(&dir, &["rev-parse", "HEAD"]);
        std::fs::write(dir.join("b.txt"), "two").unwrap();
        run(&dir, &["add", "b.txt"]);
        run(&dir, &["commit", "-m", "second"]);
        assert_ne!(first, git_out(&dir, &["rev-parse", "HEAD"]));

        let s = dir.to_string_lossy().to_string();
        let created = create_worktree(&s, Path::new(".worktrees"), "based", None, Some(&first))
            .await
            .unwrap();
        assert_eq!(git_out(Path::new(&created.path), &["rev-parse", "HEAD"]), first);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A submodule's common dir lives under the super project's
    /// `.git/modules/<name>`; the root must still resolve against the
    /// submodule's own checkout, never inside git metadata.
    #[tokio::test]
    async fn worktree_root_uses_a_submodules_checkout() {
        let super_repo = init_repo("git-wt-super");
        let sub_repo = init_repo("git-wt-sub");
        run(
            &super_repo,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                sub_repo.to_str().unwrap(),
                "mod",
            ],
        );
        run(&super_repo, &["commit", "-m", "add submodule"]);
        let sub = super_repo.join("mod");

        let root = worktree_root(&sub.to_string_lossy(), Path::new(".worktrees"))
            .await
            .unwrap();
        assert_eq!(
            root,
            plain_path(std::fs::canonicalize(&sub).unwrap()).join(".worktrees"),
            "the root belongs to the submodule's checkout, not .git/modules"
        );

        let _ = std::fs::remove_dir_all(&super_repo);
        let _ = std::fs::remove_dir_all(&sub_repo);
    }

    /// A bare repository has no working tree to branch off.
    #[tokio::test]
    async fn worktree_create_refuses_a_bare_repository() {
        let dir = temp_dir("git-wt-bare");
        run(&dir, &["init", "--bare", "-b", "main"]);
        let s = dir.to_string_lossy().to_string();

        let error = create_worktree(&s, Path::new(".worktrees"), "x", None, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("bare"), "{error}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Porcelain's detached/locked blocks: the branch line is absent, so the
    /// row must render as detached rather than inventing a branch.
    #[test]
    fn parse_worktree_porcelain_reads_main_detached_and_locked() {
        let text = "worktree /repo\nHEAD abc\nbranch refs/heads/main\n\n\
                    worktree /repo/.worktrees/wt\nHEAD def\ndetached\nlocked\n";
        let entries = parse_worktree_porcelain(text);
        assert_eq!(entries.len(), 2);
        assert!(entries[0].main);
        assert_eq!(entries[0].branch.as_deref(), Some("main"));
        assert!(!entries[1].main);
        assert_eq!(entries[1].branch, None);
        assert_eq!(entries[1].path, "/repo/.worktrees/wt");
    }

    #[test]
    fn normalize_name_rejects_dotdot_and_punctuation_only() {
        assert!(normalize_name("a..b").unwrap_err().to_string().contains(".."));
        assert!(normalize_name("...").is_err());
        assert!(normalize_name("-_-").is_err());
    }

    /// A root outside the repository cannot dirty the primary checkout, so the
    /// reminder stays quiet even though `check-ignore` never sees the path.
    #[tokio::test]
    async fn worktree_create_outside_the_repository_is_quiet() {
        let dir = init_repo("git-wt-outside");
        let elsewhere = temp_dir("git-wt-elsewhere");
        let s = dir.to_string_lossy().to_string();

        let created = create_worktree(&s, &elsewhere, "out", None, None).await.unwrap();
        assert!(created.root_ignored);
        assert!(Path::new(&created.path).starts_with(&elsewhere));

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&elsewhere);
    }
}
