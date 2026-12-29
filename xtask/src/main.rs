use std::path::{Path, PathBuf};
use std::process::{Command, exit};

mod client_seam_guard;
mod codex_gate;
mod doc_drift;
mod doc_links;
mod generation_guard;
mod metrics;
mod release;
mod source_scan;
mod structure_guard;

#[path = "../../src/feishu/manifest.rs"]
#[allow(dead_code)]
pub(crate) mod feishu_manifest;
#[path = "../../src/state_format.rs"]
#[allow(dead_code)]
pub(crate) mod state_format;

fn main() {
    let task = std::env::args().nth(1).unwrap_or_else(|| {
        eprintln!("Usage: cargo xtask <task>");
        eprintln!(
            "Tasks: check, test, clippy, fmt, audit, check-commit-msg, check-generation, \
             check-client-seam, check-fixture-format, check-doc-drift, check-doc-links, \
             check-structure, metrics, release"
        );
        exit(1);
    });

    match task.as_str() {
        "check" => run("check"),
        "test" => run("test"),
        "clippy" => run_clippy(),
        "fmt" => run_fmt(),
        "audit" => run_audit(),
        "check-commit-msg" => run_check_commit_msg(),
        "check-generation" => generation_guard::run(),
        "check-client-seam" => client_seam_guard::run(),
        "check-fixture-format" => check_fixture_format(),
        "check-doc-drift" => doc_drift::run(),
        "check-doc-links" => doc_links::run(),
        "check-structure" => structure_guard::cli(),
        "metrics" => metrics::cli(),
        "release" => release::cli(),
        other => {
            eprintln!(
                "Unknown task: {other}. Available: check, test, clippy, fmt, audit, check-commit-msg, \
                 check-generation, check-client-seam, check-fixture-format, check-doc-drift, \
                 check-doc-links, check-structure, metrics, release"
            );
            exit(1);
        }
    }
}

/// Environment override for [`repo_root`], naming a checkout to treat as the
/// repository root. A value that is not one is a loud error, not a fallthrough.
pub(crate) const REPO_ROOT_ENV: &str = "COLA_REPO_ROOT";

/// The repository root: xtask lives directly under it.
///
/// Resolved at **runtime**, because `env!("CARGO_MANIFEST_DIR")` is baked in at
/// compile time: one `target/` shared between checkouts, or a worktree removed
/// after its build, leaves the binary naming a checkout that is gone (#850).
pub(crate) fn repo_root() -> PathBuf {
    resolve_repo_root(
        std::env::var_os(REPO_ROOT_ENV).map(PathBuf::from),
        std::env::current_exe().ok(),
        std::env::current_dir().ok(),
        Path::new(env!("CARGO_MANIFEST_DIR")),
    )
}

/// The precedence [`repo_root`] follows. Every candidate is injected so the
/// order is testable without touching the process environment.
fn resolve_repo_root(
    override_root: Option<PathBuf>,
    exe: Option<PathBuf>,
    cwd: Option<PathBuf>,
    manifest_dir: &Path,
) -> PathBuf {
    if let Some(root) = override_root {
        assert!(
            is_repo_root(&root),
            "{REPO_ROOT_ENV}={} is not a repository root: it holds no Cargo.toml \
             next to an xtask/Cargo.toml",
            root.display()
        );
        return root;
    }
    exe.as_deref()
        .and_then(artifact_owner)
        .or_else(|| cwd.as_deref().and_then(ancestor_repo_root))
        .or_else(|| ancestor_repo_root(manifest_dir))
        .or_else(|| manifest_dir.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| manifest_dir.to_path_buf())
}

/// The checkout that owns `exe`'s build: the `target/` directory it sits under
/// belongs to the checkout whose artifacts it is, whatever tree compiled it.
fn artifact_owner(exe: &Path) -> Option<PathBuf> {
    exe.ancestors()
        .find(|ancestor| ancestor.file_name().is_some_and(|name| name == "target"))
        .and_then(Path::parent)
        .filter(|root| is_repo_root(root))
        .map(Path::to_path_buf)
}

/// The nearest ancestor of `start` that is a repository root.
fn ancestor_repo_root(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .find(|candidate| is_repo_root(candidate))
        .map(Path::to_path_buf)
}

/// A repository root holds the workspace manifest and xtask's own.
fn is_repo_root(candidate: &Path) -> bool {
    candidate.join("Cargo.toml").is_file() && candidate.join("xtask/Cargo.toml").is_file()
}

fn run_check_commit_msg() {
    let file = std::env::args().nth(2).unwrap_or_else(|| {
        eprintln!("usage: cargo xtask check-commit-msg <commit-msg-file>");
        exit(1);
    });
    let subject = std::fs::read_to_string(&file)
        .unwrap_or_else(|e| {
            eprintln!("error: reading {file}: {e}");
            exit(1);
        })
        // The first non-comment, non-blank line is the subject. Comment (`#`)
        // and blank lines are git's own scaffolding.
        .lines()
        .find(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .unwrap_or_default()
        .to_string();
    if let Err(msg) = validate_subject(&subject) {
        eprintln!("{msg}");
        exit(1);
    }
}

pub(crate) const TYPES: &[&str] = &[
    "feat", "fix", "docs", "style", "refactor", "test", "chore", "ci", "build", "perf", "revert",
];

fn validate_subject(subject: &str) -> Result<(), String> {
    // Tolerate git-generated merge/revert messages.
    if subject.starts_with("Merge") || subject.starts_with("Revert") {
        return Ok(());
    }

    if !is_conventional(subject) {
        return Err(format!(
            "error: commit subject must follow Conventional Commits\n  \
             <type>(<scope>)?: <subject>\n  \
             types: feat, fix, docs, style, refactor, test, chore, ci, build, perf, revert\n  \
             got: {subject}"
        ));
    }

    let len = subject.chars().count();
    if len > 72 {
        return Err(format!(
            "error: commit subject is {len} chars (max 72)\n  {subject}"
        ));
    }
    Ok(())
}

/// `feat(scope)!: subject` — `<type>(<scope>)?(!)?: <non-empty subject>`.
fn is_conventional(subject: &str) -> bool {
    let type_end = subject
        .char_indices()
        .find(|&(_, c)| matches!(c, '(' | '!' | ':'))
        .map(|(i, _)| i)
        .unwrap_or(subject.len());
    if !TYPES.contains(&&subject[..type_end]) {
        return false;
    }

    let mut rest = &subject[type_end..];
    if let Some(inner) = rest.strip_prefix('(') {
        let Some(close) = inner.find(')') else {
            return false;
        };
        let scope = &inner[..close];
        if scope.is_empty()
            || !scope
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        {
            return false;
        }
        rest = &inner[close + 1..];
    }
    if let Some(r) = rest.strip_prefix('!') {
        rest = r;
    }
    matches!(rest.strip_prefix(": "), Some(s) if !s.is_empty())
}

fn run(sub: &str) {
    let status = Command::new("cargo")
        .args([sub, "--workspace", "--exclude", "xtask"])
        .status()
        .unwrap();
    if !status.success() {
        exit(status.code().unwrap_or(1));
    }
}

fn run_clippy() {
    let status = Command::new("cargo")
        .args([
            "clippy",
            "--workspace",
            "--exclude",
            "xtask",
            "--",
            "-D",
            "warnings",
        ])
        .status()
        .unwrap();
    if !status.success() {
        exit(status.code().unwrap_or(1));
    }
}

fn run_fmt() {
    let status = Command::new("cargo")
        .args(["fmt", "--all", "--", "--check"])
        .status()
        .unwrap();
    if !status.success() {
        exit(status.code().unwrap_or(1));
    }
}

/// The Codex proxy fixture is compiled by `rustc` from an `include_str!` file
/// outside the crate's module tree, so `cargo fmt --all` and clippy never see
/// it. This is its format gate: the same `rustfmt --check` the rest of the tree
/// gets, with the edition the fixture is compiled under.
fn check_fixture_format() {
    let rustfmt = std::env::var_os("RUSTFMT").unwrap_or_else(|| "rustfmt".into());
    for fixture in [
        repo_root().join("src/codex/fixtures/proxy_fixture.rs"),
        repo_root().join("src/acp/fixtures/fake_acp_agent.rs"),
    ] {
        let status = Command::new(&rustfmt)
            .args(["--edition", "2024", "--check"])
            .arg(&fixture)
            .status()
            .unwrap_or_else(|error| {
                eprintln!("error: running rustfmt on {}: {error}", fixture.display());
                exit(1);
            });
        if !status.success() {
            eprintln!(
                "{} is not rustfmt-clean; run: rustfmt --edition 2024 {}",
                fixture.display(),
                fixture.display()
            );
            exit(status.code().unwrap_or(1));
        }
    }
}

fn run_audit() {
    let status = Command::new("cargo").args(["deny", "check"]).status().unwrap();
    if !status.success() {
        eprintln!("Dependency audit failed. Install cargo-deny: cargo install cargo-deny");
        exit(status.code().unwrap_or(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_conventional_subjects() {
        for s in [
            "feat: add thing",
            "fix(core): correct bug",
            "docs(bridge): update readme",
            "refactor!: big change",
            "feat(scope)!: breaking",
            "chore: bump deps",
            "ci(github): cache cargo",
        ] {
            assert!(is_conventional(s), "{s} should be valid");
        }
    }

    #[test]
    fn rejects_invalid_subjects() {
        for s in [
            "",
            "added thing",
            "feat",
            "feat:",
            "feat: ",
            "feat() : x",
            "feat(Scope): x",
            "feat(scope) x",
            "fix : x",
            "unknown: x",
            "feat(): x",
        ] {
            assert!(!is_conventional(s), "{s} should be invalid");
        }
    }

    #[test]
    fn merge_and_revert_subjects_are_tolerated() {
        assert!(validate_subject("Merge branch 'main'").is_ok());
        assert!(validate_subject("Revert \"feat: add thing\"").is_ok());
    }

    /// A scratch directory removed when the test returns.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("cola-repo-root-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        /// A directory shaped like a checkout: a root carrying xtask's manifest.
        fn checkout(&self, name: &str) -> PathBuf {
            let root = self.0.join(name);
            std::fs::create_dir_all(root.join("xtask")).unwrap();
            std::fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
            std::fs::write(root.join("xtask/Cargo.toml"), "[package]\nname = \"xtask\"\n").unwrap();
            root
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_override_wins() {
        let scratch = Scratch::new("override");
        let chosen = scratch.checkout("chosen");
        let elsewhere = scratch.checkout("elsewhere");
        let exe = elsewhere.join("target/debug/deps/xtask-deadbeef");
        assert_eq!(
            resolve_repo_root(
                Some(chosen.clone()),
                Some(exe),
                Some(elsewhere.clone()),
                &elsewhere.join("xtask")
            ),
            chosen
        );
    }

    #[test]
    #[should_panic(expected = "COLA_REPO_ROOT")]
    fn an_override_that_is_not_a_root_is_refused() {
        let scratch = Scratch::new("bogus");
        let real = scratch.checkout("real");
        resolve_repo_root(
            Some(scratch.0.join("no-such-checkout")),
            None,
            Some(real),
            Path::new("/nowhere/xtask"),
        );
    }

    #[test]
    fn the_artifact_owner_beats_the_cwd() {
        let scratch = Scratch::new("artifact");
        let owner = scratch.checkout("owner");
        let elsewhere = scratch.checkout("elsewhere");
        // Built in `owner`'s shared target, run once that tree is gone: the
        // artifact still names its owner (#850).
        let exe = owner.join("target/debug/deps/xtask-deadbeef");
        assert_eq!(
            resolve_repo_root(
                None,
                Some(exe),
                Some(elsewhere),
                &scratch.0.join("deleted-worktree/xtask")
            ),
            owner
        );
    }

    #[test]
    fn the_cwd_is_walked_up_from_a_nested_directory() {
        let scratch = Scratch::new("cwd");
        let checkout = scratch.checkout("checkout");
        let nested = checkout.join("xtask/src");
        std::fs::create_dir_all(&nested).unwrap();
        // The executable sits under a `target/` that belongs to no checkout.
        let exe = scratch.0.join("stray/target/debug/xtask");
        assert_eq!(
            resolve_repo_root(
                None,
                Some(exe),
                Some(nested),
                &scratch.0.join("deleted-worktree/xtask")
            ),
            checkout
        );
    }

    #[test]
    fn the_compile_time_manifest_is_the_last_resort() {
        let scratch = Scratch::new("fallback");
        let gone = scratch.0.join("deleted-worktree");
        assert_eq!(resolve_repo_root(None, None, None, &gone.join("xtask")), gone);
    }

    #[test]
    fn the_live_repository_root_resolves() {
        let root = repo_root();
        assert!(
            root.join("xtask/Cargo.toml").is_file(),
            "{} is not the repository root",
            root.display()
        );
    }

    #[test]
    fn overlong_subject_is_rejected() {
        let long = format!("docs: {}", "x".repeat(70));
        assert_eq!(long.chars().count(), 76);
        assert!(validate_subject(&long).is_err());
        // Exactly 72 chars is the boundary — still valid.
        let boundary = format!("docs: {}", "x".repeat(66));
        assert_eq!(boundary.chars().count(), 72);
        assert!(validate_subject(&boundary).is_ok());
    }
}
