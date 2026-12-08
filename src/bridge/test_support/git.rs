//! Temporary git repositories and index corruption helpers.

/// Create a temp work dir, set it as the process cwd (sessions are created
/// in cwd, and tests must never operate in the cola repo) and return it.
/// The returned TempDir must stay alive for the test's duration.
pub(crate) fn test_work_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::env::set_current_dir(dir.path()).unwrap();
    dir
}

/// Run a git command in `dir`, panicking on failure (test setup helper).
pub(crate) fn git_in(dir: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(["-C"])
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A temp git repo on branch `main` with one commit — a real work context
/// for the Turn Footer tests (ADR-0019). The returned TempDir must stay
/// alive for the test's duration.
pub(crate) fn git_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git_in(dir.path(), &["init", "-b", "main"]);
    git_in(dir.path(), &["config", "user.email", "test@example.com"]);
    git_in(dir.path(), &["config", "user.name", "test"]);
    std::fs::write(dir.path().join("a.txt"), "hello").unwrap();
    git_in(dir.path(), &["add", "a.txt"]);
    git_in(dir.path(), &["commit", "-m", "init"]);
    dir
}

/// Break a repository's index (a directory cannot be mapped as the index
/// file): `git status --porcelain` fails while `git rev-parse` still reads
/// HEAD. Lets a test prove a cheap HEAD read did not touch the index (#1219)
/// and that a failed status read yields no full state (ADR-0019).
pub(crate) fn break_git_index(repo: &std::path::Path) {
    let index = repo.join(".git/index");
    std::fs::remove_file(&index).unwrap();
    std::fs::create_dir(&index).unwrap();
}

/// Replace a repository's index with a named pipe: `git status` blocks on open
/// forever, while `git rev-parse` never touches it — the #1219 proof that a
/// cheap HEAD read does not open the index. Unix-only: Windows has no FIFOs.
#[cfg(unix)]
pub(crate) fn stall_git_index(repo: &std::path::Path) {
    let index = repo.join(".git/index");
    std::fs::remove_file(&index).unwrap();
    let out = std::process::Command::new("mkfifo").arg(&index).status().unwrap();
    assert!(out.success(), "mkfifo the index file");
}
