//! ACP host path resolution and Root Set classification (ADR-0147 decision 4).
//!
//! Paths are resolved at time of use, through symlinks, from the longest
//! existing ancestor and compared by path component. A path outside the
//! Session's root set asks the user for confirmation; writes to known
//! execution-controlling files ask even inside the root set.

use std::path::{Component, Path, PathBuf};

/// The resolved form of one host path and whether it sits inside the root set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedHostPath {
    pub(crate) path: PathBuf,
    pub(crate) in_root: bool,
}

/// The workspace roots one ACP Session may touch without confirmation.
#[derive(Debug, Clone)]
pub(crate) struct RootSet {
    base: PathBuf,
    roots: Vec<PathBuf>,
}

impl RootSet {
    /// Build a root set from a Session's `cwd` and resolve it now. A missing
    /// or unreadable root fails closed rather than widening the scope.
    pub(crate) fn new(cwd: &str) -> Result<Self, String> {
        Self::new_with_additional(cwd, &[])
    }

    /// Build a root set from a Session's effective `cwd` and its
    /// `additionalDirectories` (a child's own reported or inherited values).
    /// Every additional directory must be absolute and resolvable; a broken
    /// root fails closed rather than silently widening the scope.
    pub(crate) fn new_with_additional(cwd: &str, additional: &[String]) -> Result<Self, String> {
        let base = absolute_path(Path::new(cwd))?;
        let mut roots = vec![canonical_root(&base)?];
        for directory in additional {
            let path = Path::new(directory);
            if !path.is_absolute() {
                return Err(format!(
                    "additional directory `{directory}` must be an absolute path"
                ));
            }
            let root = canonical_root(&absolute_path(path)?)?;
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
        Ok(Self { base, roots })
    }

    /// Resolve `raw` against the Session `cwd` (relative paths only) and
    /// classify whether the resolved path remains inside any root. A symlink
    /// escaping a root, or `..` in a not-yet-existing tail, is resolved by the
    /// real path and compared by component; resolution failures fail closed.
    pub(crate) fn resolve(&self, raw: &str) -> Result<ResolvedHostPath, String> {
        if raw.trim().is_empty() {
            return Err("path is empty".to_string());
        }
        let requested = Path::new(raw);
        let candidate = if requested.is_absolute() {
            requested.to_path_buf()
        } else {
            self.base.join(requested)
        };
        let path = resolve_components(&candidate)?;
        let in_root = self.roots.iter().any(|root| path.starts_with(root));
        Ok(ResolvedHostPath { path, in_root })
    }

    /// The anchor directory for a verified open: the matched in-root root
    /// when the path is inside the Root Set, else `/` for a confirmed
    /// out-of-root target.
    pub(crate) fn anchor_for(&self, resolved: &Path) -> PathBuf {
        self.roots
            .iter()
            .find(|root| resolved.starts_with(root))
            .cloned()
            .unwrap_or_else(|| PathBuf::from("/"))
    }

    /// Whether a resolved in-root path is execution-controlling and therefore
    /// requires confirmation even inside the Root Set.
    pub(crate) fn is_execution_controlling(&self, resolved: &Path) -> bool {
        for root in &self.roots {
            if let Ok(relative) = resolved.strip_prefix(root) {
                return execution_controlling_relative(relative);
            }
        }
        false
    }
}

fn absolute_path(path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        std::path::absolute(path).map_err(|error| format!("could not resolve `{}`: {error}", path.display()))
    }
}

fn canonical_root(path: &Path) -> Result<PathBuf, String> {
    let canonical = std::fs::canonicalize(path)
        .map_err(|error| format!("could not resolve root `{}`: {error}", path.display()))?;
    let metadata = std::fs::metadata(&canonical)
        .map_err(|error| format!("could not inspect root `{}`: {error}", canonical.display()))?;
    if !metadata.is_dir() {
        return Err(format!("root `{}` is not a directory", canonical.display()));
    }
    Ok(canonical)
}

/// Resolve one absolute candidate to a real path even when its leaf does not
/// exist yet: canonicalize the longest existing prefix (resolving symlinks)
/// and append the missing tail only when the tail has no `..` escape.
fn resolve_components(candidate: &Path) -> Result<PathBuf, String> {
    let absolute = absolute_path(candidate)?;
    let mut existing = absolute.as_path();
    loop {
        match std::fs::symlink_metadata(existing) {
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let Some(parent) = existing.parent() else {
                    return Err(format!(
                        "could not resolve `{}`: no existing ancestor",
                        absolute.display()
                    ));
                };
                if parent == existing {
                    return Err(format!(
                        "could not resolve `{}`: no existing ancestor",
                        absolute.display()
                    ));
                }
                existing = parent;
            }
            Err(error) => {
                return Err(format!("could not resolve `{}`: {error}", absolute.display()));
            }
        }
    }
    let canonical = std::fs::canonicalize(existing)
        .map_err(|error| format!("could not resolve `{}`: {error}", existing.display()))?;
    let tail = absolute
        .strip_prefix(existing)
        .map_err(|_| format!("could not resolve `{}`", absolute.display()))?;
    let mut resolved = canonical;
    for component in tail.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => resolved.push(part),
            // A missing tail containing `..` cannot be resolved safely: the
            // directory it would traverse does not exist on disk.
            Component::ParentDir => {
                return Err(format!(
                    "could not resolve `{}`: `..` in a not-yet-existing path",
                    absolute.display()
                ));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!("could not resolve `{}`", absolute.display()));
            }
        }
    }
    Ok(resolved)
}

fn execution_controlling_relative(relative: &Path) -> bool {
    let parts: Vec<String> = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().to_lowercase()),
            _ => None,
        })
        .collect();
    let Some(last) = parts.last().map(String::as_str) else {
        return false;
    };
    let has_pair =
        |first: &str, second: &str| parts.windows(2).any(|pair| pair[0] == first && pair[1] == second);
    // Version-control hooks, configuration and worktree/submodule pointers.
    if has_pair(".git", "hooks")
        || has_pair(".hg", "hooks")
        || has_pair(".svn", "hooks")
        || parts.iter().any(|part| part == ".githooks" || part == ".husky")
        || last == ".git"
    {
        return true;
    }
    if parts
        .windows(2)
        .any(|pair| pair[0] == ".git" && matches!(pair[1].as_str(), "config" | "hooks" | "modules"))
        || parts.windows(2).any(|pair| pair[0] == ".hg" && pair[1] == "hgrc")
    {
        return true;
    }
    // CI workflows/actions also run commands from repository files.
    if has_pair(".github", "workflows") || has_pair(".github", "actions") {
        return true;
    }
    // Agent and editor settings directories.
    const SETTINGS_DIRS: &[&str] = &[
        ".claude",
        ".opencode",
        ".codex",
        ".gemini",
        ".cursor",
        ".vscode",
        ".idea",
        ".zed",
        ".fleet",
        ".aider",
        ".continue",
        ".roo",
        ".windsurf",
        ".amp",
    ];
    if parts.iter().any(|part| SETTINGS_DIRS.contains(&part.as_str())) {
        return true;
    }
    // MCP configuration files, wherever they sit in the workspace.
    if matches!(
        last,
        "mcp.json" | ".mcp.json" | "mcp_config.json" | ".mcp-config.json"
    ) || last.ends_with(".mcp.json")
    {
        return true;
    }
    matches!(
        last,
        ".editorconfig"
            | ".claude.json"
            | "claude.json"
            | "opencode.json"
            | "opencode.jsonc"
            | "codex.toml"
            | ".aider.conf.yml"
            | ".cursorrules"
            | ".windsurfrules"
            | "agents.md"
            | "claude.md"
            | "gemini.md"
            | "copilot-instructions.md"
    )
}
