//! `cargo xtask release <version>` — the release cut (ADR-0033).
//!
//! The cut bumps `Cargo.toml`/`Cargo.lock` on a `release/<version>` branch,
//! opens a PR, watches every check, rebase-merges it with the admin
//! bypass, and only then tags the **merged** commit on `main` and pushes the
//! tag — `release.yml` takes over from there. Tagging a branch commit is the
//! `0.7.0` failure: a rebase merge can rewrite it, leaving the tag off `main`.
//!
//! A re-run resumes from whatever state it finds: a fresh cut, a release
//! branch waiting to merge, or a merged cut whose tag is still missing. The
//! state classification ([`plan`]) is pure and tested; the side effects are
//! plain git/gh invocations.

use semver::Version;
use serde::Deserialize;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::state_format::{validate_release_fixture, validate_target_fixture};

pub type Result<T> = std::result::Result<T, String>;

const SMOKE_CHECKLIST: &str = "\
Release smoke test (run it in a real Feishu chat; CONTRIBUTING.md has the how-to):
  1. Send a message: the Done card renders and updates in place.
  2. With /autoaccept off, trigger a tool permission: the permission card's
     允许一次 / 始终允许 / 拒绝 buttons round-trip and the answer reaches the tool.
  3. Trigger the question tool: the question card's buttons round-trip.
  4. /cat <a few-hundred-line file>: the viewer card renders, the pager and
     重新读取 / 发送为文件 round-trip.
  5. /model: the model picker card appears.
  6. /dir <non-git directory>: the session starts without error.";

/// Parse `cargo xtask release <version> [--yes]` and run the cut.
pub fn cli() -> ! {
    let mut yes = false;
    let mut target: Option<Version> = None;
    for arg in std::env::args().skip(2) {
        match arg.as_str() {
            "--yes" | "-y" => yes = true,
            "--help" | "-h" => {
                println!("usage: cargo xtask release <version> [--yes]");
                std::process::exit(0);
            }
            other if other.starts_with('-') => die(&format!("unknown flag `{other}`")),
            _ if target.is_some() => die("expected exactly one <version>"),
            other => {
                target = Some(
                    Version::parse(other)
                        .unwrap_or_else(|e| die(&format!("invalid semver `<version>` `{other}`: {e}"))),
                );
            }
        }
    }
    let Some(target) = target else {
        die("usage: cargo xtask release <version> [--yes]");
    };

    if let Err(e) = run(&target, yes) {
        die(&format!("release {target}: {e}"));
    }
    println!(
        "Tagged {target}. The Release workflow is building the artifacts now:\n  \
         gh run list --workflow=release.yml --limit 1"
    );
    std::process::exit(0);
}

fn die(message: &str) -> ! {
    eprintln!("{message}");
    std::process::exit(1);
}

/// The repository state a cut starts from; gathered once, classified purely.
#[derive(Debug)]
struct Facts {
    branch: String,
    clean: bool,
    manifest: Version,
    tag_exists: bool,
}

/// What the state calls for; `Refuse` carries the reason to print.
#[derive(Debug, PartialEq, Eq)]
enum CutPlan {
    Refuse(String),
    FreshCut,
    ResumeBeforeMerge,
    ResumeAfterMerge,
}

/// Classify a cut. Pure, so the state table is testable without git/gh: which
/// action to take is exactly the decision the `0.7.0` drift got wrong.
fn plan(facts: &Facts, target: &Version, release_branch: &str) -> CutPlan {
    if facts.tag_exists {
        return CutPlan::Refuse(format!("tag {target} already exists"));
    }
    if facts.branch == "main" {
        if facts.manifest == *target {
            return CutPlan::ResumeAfterMerge;
        }
        if facts.manifest > *target {
            return CutPlan::Refuse(format!(
                "main is already at {}, which is not below {target}",
                facts.manifest
            ));
        }
        if !facts.clean {
            return CutPlan::Refuse("working tree is not clean; commit or stash first".into());
        }
        return CutPlan::FreshCut;
    }
    if facts.branch == release_branch {
        if facts.manifest == *target {
            return CutPlan::ResumeBeforeMerge;
        }
        return CutPlan::Refuse(format!(
            "{release_branch} is at version {}, expected {target}; delete the branch and re-run",
            facts.manifest
        ));
    }
    CutPlan::Refuse(format!(
        "on branch {}; run from main (or {release_branch} when resuming)",
        facts.branch
    ))
}

fn run(target: &Version, yes: bool) -> Result<()> {
    let release_branch = format!("release/{target}");
    git(&["fetch", "--tags", "--quiet"])?;
    let mut plan = classify(target, &release_branch)?;
    if !matches!(plan, CutPlan::Refuse(_)) && !git(&["status", "--porcelain"])?.is_empty() {
        return Err(
            "working tree is not clean; commit or stash before the state preflight \
             so it validates the tree that will be tagged"
                .into(),
        );
    }
    if matches!(plan, CutPlan::ResumeBeforeMerge)
        && matches!(pr_state(&release_branch)?, Some(PrState::Merged))
    {
        println!("Release PR for {release_branch} is already merged; switching to main...");
        git_ok(&["switch", "main"])?;
        plan = classify(target, &release_branch)?;
    }
    let mut expected_parent: Option<String> = None;
    let mut expected_head: Option<String> = None;
    match plan {
        CutPlan::Refuse(_) => {}
        CutPlan::FreshCut | CutPlan::ResumeAfterMerge => {
            let before = git(&["rev-parse", "HEAD"])?;
            println!("Syncing main...");
            git_ok(&["pull", "--ff-only"])?;
            let after = git(&["rev-parse", "HEAD"])?;
            if after != before {
                return Err(format!(
                    "main was fast-forwarded to {after}; re-run `cargo xtask release {target}` \
                     from the synced tree so the state preflight uses its format contract"
                ));
            }
            let origin_main = git(&["rev-parse", "origin/main"])?;
            if after != origin_main {
                return Err(format!(
                    "local main ({after}) differs from origin/main ({origin_main}); \
                     sync main before cutting"
                ));
            }
            plan = classify(target, &release_branch)?;
            match plan {
                CutPlan::FreshCut => expected_parent = Some(after),
                CutPlan::ResumeAfterMerge => expected_head = Some(after),
                _ => {}
            }
        }
        CutPlan::ResumeBeforeMerge => {
            git(&["fetch", "origin", "main", "--quiet"])?;
            if git(&["merge-base", "--is-ancestor", "origin/main", "HEAD"]).is_err() {
                return Err(format!(
                    "main moved beyond {release_branch}; rebase the release branch onto \
                     origin/main and re-run so the state preflight checks the tree that will be tagged"
                ));
            }
            expected_parent = Some(git(&["rev-parse", "origin/main"])?);
        }
    }
    if !matches!(plan, CutPlan::Refuse(_)) {
        preflight_release_state(target)?;
    }
    match plan {
        CutPlan::Refuse(why) => Err(why),
        CutPlan::ResumeAfterMerge => finish_tag(target, None, expected_head.as_deref()),
        CutPlan::ResumeBeforeMerge => merge_flow(&release_branch, target, expected_parent.as_deref()),
        CutPlan::FreshCut => {
            if !yes && !confirm_smoke()? {
                return Err("smoke test not confirmed — run it, then retry (or pass --yes)".into());
            }
            fresh_cut(target, &release_branch)?;
            merge_flow(&release_branch, target, expected_parent.as_deref())
        }
    }
}

fn classify(target: &Version, release_branch: &str) -> Result<CutPlan> {
    let facts = Facts {
        branch: git(&["rev-parse", "--abbrev-ref", "HEAD"])?,
        clean: git(&["status", "--porcelain"])?.is_empty(),
        manifest: package_version(&read_manifest()?)?,
        tag_exists: !git(&["tag", "--list", &target.to_string()])?.is_empty(),
    };
    Ok(plan(&facts, target, release_branch))
}

/// The highest shipped release tag below `target` (issue #1439).
fn previous_release(tags: &[String], target: &Version) -> Result<Version> {
    tags.iter()
        .filter_map(|tag| Version::parse(tag).ok())
        .filter(|version| version < target)
        .max()
        .ok_or_else(|| format!("no previous release tag below {target} to verify"))
}

/// The release preflight compares both the previous shipped tag's state
/// fixture and the target release's fixture with the current reader contract.
/// The caller syncs `main` and fetches tags first on main-branch states.
fn preflight_release_state(target: &Version) -> Result<()> {
    let tags: Vec<String> = git(&["tag", "--list"])?
        .lines()
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .map(str::to_string)
        .collect();
    let previous = previous_release(&tags, target)?;
    let root = crate::repo_root().join("tests/fixtures/releases");
    let previous_files = validate_release_fixture(&root.join(previous.to_string()))
        .map_err(|error| format!("previous release {previous} state fixture: {error}"))?;
    let target_files = validate_target_fixture(&root.join(target.to_string())).map_err(|error| {
        format!(
            "release {target} state fixture: {error}; add tests/fixtures/releases/{target}/ \
                 at the current writer formats (copy {previous}/ if durable formats did not \
                 change) and append any new format version to src/state_format.rs"
        )
    })?;
    println!(
        "Release state preflight: previous {previous} fixture ({} files) readable; \
         target {target} fixture ({} files) matches current state formats.",
        previous_files.len(),
        target_files.len()
    );
    Ok(())
}

/// Bump the manifest and push `release/<version>` with a single commit.
fn fresh_cut(target: &Version, release_branch: &str) -> Result<()> {
    let current = package_version(&read_manifest()?)?;
    if current >= *target {
        return Err(format!(
            "main moved to {current} while preparing; expected a version below {target}"
        ));
    }

    git_ok(&["switch", "-c", release_branch])?;
    println!("Bumping version to {target} on {release_branch}...");
    let path = manifest_path();
    let text = std::fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let bumped = bump_manifest(&text, target)?;
    std::fs::write(&path, bumped).map_err(|e| format!("write {}: {e}", path.display()))?;
    cargo_update_workspace()?;

    git_ok(&["add", "Cargo.toml", "Cargo.lock"])?;
    git_ok(&[
        "commit",
        "-m",
        &format!("chore(release): bump version to {target}"),
    ])?;
    println!("Pushing {release_branch}...");
    git_ok(&["push", "-u", "origin", release_branch])
}

/// Open (or reuse) the release PR, wait for CI, and merge it.
fn merge_flow(release_branch: &str, target: &Version, expected_parent: Option<&str>) -> Result<()> {
    match pr_state(release_branch)? {
        None => {
            println!("Opening the release PR...");
            gh(&[
                "pr",
                "create",
                "--base",
                "main",
                "--head",
                release_branch,
                "--title",
                &format!("chore(release): bump version to {target}"),
                "--body",
                &pr_body(target),
            ])?;
        }
        Some(PrState::Closed) => {
            return Err(format!(
                "the PR for {release_branch} is closed; delete the branch and re-run"
            ));
        }
        Some(PrState::Open | PrState::Merged) => {}
    }

    match pr_state(release_branch)? {
        Some(PrState::Merged) => {}
        Some(PrState::Open) => {
            println!("Waiting for CI on {release_branch}...");
            watch_checks(release_branch)?;
            println!("CI is green; rebase-merging with the admin bypass...");
            gh(&["pr", "merge", release_branch, "--rebase", "--admin"])?;
        }
        Some(PrState::Closed) | None => {
            return Err(format!("PR for {release_branch} vanished; re-run"));
        }
    }
    finish_tag(target, expected_parent, None)
}

/// Pull the merged `main` and tag its HEAD.
fn finish_tag(target: &Version, expected_parent: Option<&str>, expected_head: Option<&str>) -> Result<()> {
    println!("Syncing main and tagging the merged commit...");
    git_ok(&["switch", "main"])?;
    git_ok(&["pull", "--ff-only"])?;
    let manifest = package_version(&read_manifest()?)?;
    if manifest != *target {
        return Err(format!(
            "after merge, main's version is {manifest}, expected {target}"
        ));
    }
    if let Some(expected) = expected_head {
        let head = git(&["rev-parse", "HEAD"])?;
        if head != expected {
            return Err(format!(
                "main moved after the state preflight (expected HEAD {expected}, got {head}); \
                 tag {target} withheld — re-run from the updated main so its state formats are validated"
            ));
        }
    }
    if let Some(expected) = expected_parent {
        let parent = git(&["rev-parse", "HEAD^"])?;
        if parent != expected {
            return Err(format!(
                "main moved after the state preflight (expected parent {expected}, got {parent}); \
                 tag {target} withheld — re-run from the updated main so its state formats are validated"
            ));
        }
    }
    if !git(&["tag", "--list", &target.to_string()])?.is_empty() {
        return Err(format!("tag {target} already exists"));
    }
    let sha = git(&["rev-parse", "--short", "HEAD"])?;
    println!("Tagging {sha} as {target}...");
    git_ok(&["tag", &target.to_string()])?;
    git_ok(&["push", "origin", &target.to_string()])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrState {
    Open,
    Merged,
    Closed,
}

fn pr_state(branch: &str) -> Result<Option<PrState>> {
    let out = Command::new("gh")
        .args(["pr", "view", branch, "--json", "state", "--jq", ".state"])
        .output()
        .map_err(|e| format!("failed to run gh: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.contains("no pull requests found") {
            return Ok(None);
        }
        return Err(format!("gh pr view {branch} failed: {}", stderr.trim()));
    }
    match String::from_utf8_lossy(&out.stdout).trim() {
        "OPEN" => Ok(Some(PrState::Open)),
        "MERGED" => Ok(Some(PrState::Merged)),
        "CLOSED" => Ok(Some(PrState::Closed)),
        other => Err(format!("unexpected PR state `{other}`")),
    }
}

/// Watch the PR's checks. `gh pr checks` reports "no checks reported" until the
/// workflow starts, so retry that case; live output stays on the terminal.
///
/// The `release/*` PR is where the macOS/Windows tests run (ADR-0134), and a
/// platform flake at release time should not need a manual re-run. If the first
/// watch fails, re-run the failed workflow jobs once and watch again; a second
/// failure is returned with the original one, plus how to re-run manually.
fn watch_checks(branch: &str) -> Result<()> {
    let first_error = match watch_checks_once(branch) {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };
    let failed_runs = failed_run_ids(branch);
    if failed_runs.is_empty() {
        return Err(format!(
            "{first_error}\nno failed workflow run was found to re-run; re-run the failed checks \
             with `gh run rerun --failed <run-id>` and run this command again"
        ));
    }
    println!(
        "Checks failed; re-running failed jobs once: {}",
        failed_runs.join(", ")
    );
    for run in &failed_runs {
        gh(&["run", "rerun", run, "--failed"])
            .map_err(|error| format!("could not re-run workflow run {run}: {error}\n{first_error}"))?;
    }
    // Let GitHub flip the checks back to pending before watching them again.
    const RERUN_SETTLE_SECS: u64 = 10;
    std::thread::sleep(Duration::from_secs(RERUN_SETTLE_SECS));
    let rerun_ids = failed_runs.join(", ");
    watch_checks_once(branch).map_err(|second_error| {
        format!(
            "{second_error}\nstill failing after one automatic re-run (workflow run(s): {rerun_ids}); \
             re-run one with `gh run rerun --failed <run-id>` and run this command again\nfirst \
             failure:\n{first_error}"
        )
    })
}

fn watch_checks_once(branch: &str) -> Result<()> {
    const ATTEMPTS: u32 = 30;
    for attempt in 0..ATTEMPTS {
        let child = Command::new("gh")
            .args(["pr", "checks", branch, "--watch"])
            .stdout(Stdio::inherit())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed to run gh pr checks: {e}"))?;
        let out = child
            .wait_with_output()
            .map_err(|e| format!("gh pr checks did not finish: {e}"))?;
        if out.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.contains("no checks reported") && attempt + 1 < ATTEMPTS {
            println!("CI has not reported yet; retrying in 10s...");
            std::thread::sleep(Duration::from_secs(10));
            continue;
        }
        return Err(format!("checks on {branch} did not pass:\n{}", stderr.trim()));
    }
    unreachable!("the retry loop returns on its last attempt")
}

#[derive(Deserialize)]
struct CheckRow {
    bucket: String,
    #[serde(default)]
    link: Option<String>,
}

/// The workflow run ids behind the PR's failed checks. Empty when `gh` cannot
/// list them, so the caller falls back to printing the manual re-run hint.
fn failed_run_ids(branch: &str) -> Vec<String> {
    let out = Command::new("gh")
        .args(["pr", "checks", branch, "--json", "bucket,link"])
        .output();
    let Ok(out) = out else { return Vec::new() };
    // `gh pr checks --json` exits 1 when a check failed, but still prints JSON.
    if !out.status.success() && out.status.code() != Some(1) {
        return Vec::new();
    }
    failed_run_ids_of(&out.stdout)
}

/// The unique workflow run ids among the failed checks in `gh pr checks --json`
/// output. Non-failing checks and links that are not Actions run links are
/// ignored.
fn failed_run_ids_of(json: &[u8]) -> Vec<String> {
    let Ok(checks) = serde_json::from_slice::<Vec<CheckRow>>(json) else {
        return Vec::new();
    };
    let mut runs = Vec::new();
    for check in checks {
        if check.bucket != "fail" {
            continue;
        }
        if let Some(run) = check.link.as_deref().and_then(run_id_from_link)
            && !runs.iter().any(|seen| seen == run)
        {
            runs.push(run.to_string());
        }
    }
    runs
}

/// The `<id>` in a GitHub Actions check link such as
/// `https://github.com/<owner>/<repo>/actions/runs/<id>/job/<job>`.
fn run_id_from_link(link: &str) -> Option<&str> {
    let rest = link.split_once("/runs/")?.1;
    let id = rest.split('/').next()?;
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then_some(id)
}

fn pr_body(target: &Version) -> String {
    format!(
        "## What\n\
         Release cut for `{target}`: bumps the Release Version in `Cargo.toml`.\n\n\
         ## Why\n\
         Cutting release {target}; the bump is created by `cargo xtask release` (ADR-0033).\n\n\
         ## How tested\n\
         CI gates this PR; the release smoke test was confirmed before the bump."
    )
}

fn confirm_smoke() -> Result<bool> {
    println!("{SMOKE_CHECKLIST}\n\nProceed with the release cut? [y/N]");
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| format!("failed to read confirmation: {e}"))?;
    Ok(matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
}

fn manifest_path() -> PathBuf {
    crate::repo_root().join("Cargo.toml")
}

fn read_manifest() -> Result<String> {
    let path = manifest_path();
    std::fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))
}

/// The `[package] version` of a manifest. Only the package section counts: the
/// workspace section and dependency tables also carry version keys.
pub(crate) fn package_version(text: &str) -> Result<Version> {
    let mut in_package = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_package = trimmed == "[package]";
            continue;
        }
        if !in_package {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("version")
            && let Some(value) = rest.trim_start().strip_prefix('=')
        {
            let raw = value.trim().trim_matches('"');
            return Version::parse(raw).map_err(|e| format!("Cargo.toml version `{raw}` is not semver: {e}"));
        }
    }
    Err("no `version` line in the [package] section of Cargo.toml".into())
}

/// Replace the `[package] version` line, leaving every other version key (a
/// dependency's, the workspace's) untouched.
pub(crate) fn bump_manifest(text: &str, version: &Version) -> Result<String> {
    let mut out = String::with_capacity(text.len() + 8);
    let mut in_package = false;
    let mut replaced = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_package = trimmed == "[package]";
        } else if in_package
            && !replaced
            && let Some(rest) = trimmed.strip_prefix("version")
            && rest.trim_start().starts_with('=')
        {
            out.push_str(&format!("version = \"{version}\""));
            out.push('\n');
            replaced = true;
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    if !replaced {
        return Err("no `version` line in the [package] section of Cargo.toml".into());
    }
    Ok(out)
}

fn cargo_update_workspace() -> Result<()> {
    let mut cmd = Command::new("cargo");
    cmd.args(["update", "--workspace"]);
    run_status(&mut cmd)
}

fn git(args: &[&str]) -> Result<String> {
    capture(Command::new("git").args(args))
}

fn git_ok(args: &[&str]) -> Result<()> {
    run_status(Command::new("git").args(args))
}

fn gh(args: &[&str]) -> Result<String> {
    capture(Command::new("gh").args(args))
}

fn capture(cmd: &mut Command) -> Result<String> {
    let out = cmd.output().map_err(|e| format!("failed to run {cmd:?}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{cmd:?} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn run_status(cmd: &mut Command) -> Result<()> {
    let status = cmd.status().map_err(|e| format!("failed to run {cmd:?}: {e}"))?;
    if !status.success() {
        return Err(format!("{cmd:?} exited with {status}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    const MANIFEST: &str = "\
[workspace]
members = [\".\", \"xtask\"]
resolver = \"3\"

[package]
name = \"colark\"
version = \"0.8.2\"
edition = \"2024\"

[dependencies]
serde = { version = \"1\", features = [\"derive\"] }
tokio = { version = \"1\", features = [\"full\"] }
";

    #[test]
    fn package_version_reads_the_package_section() {
        assert_eq!(package_version(MANIFEST).unwrap(), v("0.8.2"));
    }

    #[test]
    fn bump_manifest_touches_only_the_package_version() {
        let bumped = bump_manifest(MANIFEST, &v("0.9.0")).unwrap();
        assert_eq!(package_version(&bumped).unwrap(), v("0.9.0"));
        assert!(bumped.contains("serde = { version = \"1\""));
        assert!(bumped.contains("tokio = { version = \"1\""));
        assert!(!bumped.contains("0.8.2"));
    }

    #[test]
    fn manifests_without_a_package_version_are_refused() {
        let text = "[workspace]\nmembers = [\".\"]\n";
        assert!(package_version(text).is_err());
        assert!(bump_manifest(text, &v("1.0.0")).is_err());
    }

    fn facts(branch: &str, clean: bool, manifest: &str, tag_exists: bool) -> Facts {
        Facts {
            branch: branch.into(),
            clean,
            manifest: v(manifest),
            tag_exists,
        }
    }

    #[test]
    fn plan_finds_the_three_cut_states() {
        let target = v("0.9.0");
        let rb = "release/0.9.0";
        assert_eq!(
            plan(&facts("main", true, "0.8.2", false), &target, rb),
            CutPlan::FreshCut
        );
        assert_eq!(
            plan(&facts(rb, false, "0.9.0", false), &target, rb),
            CutPlan::ResumeBeforeMerge
        );
        assert_eq!(
            plan(&facts("main", true, "0.9.0", false), &target, rb),
            CutPlan::ResumeAfterMerge
        );
    }

    #[test]
    fn failed_checks_yield_unique_workflow_run_ids() {
        let json = br#"[
            {"bucket": "fail", "link": "https://github.com/SXongin/cola/actions/runs/111/job/1"},
            {"bucket": "pass", "link": "https://github.com/SXongin/cola/actions/runs/222/job/2"},
            {"bucket": "fail", "link": "https://github.com/SXongin/cola/actions/runs/111/job/3"},
            {"bucket": "fail", "link": "https://example.com/status/1"},
            {"bucket": "fail", "link": null}
        ]"#;
        assert_eq!(failed_run_ids_of(json), vec!["111".to_string()]);
    }

    #[test]
    fn malformed_check_json_yields_no_run_ids() {
        assert!(failed_run_ids_of(b"not json").is_empty());
    }

    #[test]
    fn a_failed_check_link_yields_its_run_id() {
        assert_eq!(
            run_id_from_link("https://github.com/SXongin/cola/actions/runs/12345/job/678"),
            Some("12345")
        );
        assert_eq!(
            run_id_from_link("https://github.com/SXongin/cola/actions/runs/12/job/3?check_suite_focus=true"),
            Some("12")
        );
        assert_eq!(run_id_from_link("https://example.com/status/1"), None);
        assert_eq!(
            run_id_from_link("https://github.com/SXongin/cola/actions/runs/not-a-number/job/1"),
            None
        );
    }

    #[test]
    fn plan_refuses_unsafe_states() {
        let target = v("0.9.0");
        let rb = "release/0.9.0";
        let cases = [
            (facts("main", true, "0.8.2", true), "tag"),
            (facts("main", false, "0.8.2", false), "clean"),
            (facts("main", true, "1.0.0", false), "already"),
            (facts("feat/x", true, "0.8.2", false), "branch"),
            (facts(rb, true, "0.8.2", false), "version"),
        ];
        for (state, expected) in cases {
            match plan(&state, &target, rb) {
                CutPlan::Refuse(message) => {
                    assert!(message.contains(expected), "expected {expected:?} in {message:?}")
                }
                other => panic!("expected Refuse for {state:?}, got {other:?}"),
            }
        }
    }

    fn tags(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn previous_release_is_the_highest_tag_below_target() {
        let list = tags(&["0.16.3", "0.17.1", "0.17.0", "not-a-version", "0.18.0"]);
        assert_eq!(previous_release(&list, &v("0.17.2")).unwrap(), v("0.17.1"));
        assert_eq!(previous_release(&list, &v("0.18.0")).unwrap(), v("0.17.1"));
    }

    #[test]
    fn previous_release_refuses_when_no_tag_is_below_target() {
        assert!(previous_release(&tags(&[]), &v("0.17.2")).is_err());
        assert!(previous_release(&tags(&["0.17.2", "0.18.0"]), &v("0.17.2")).is_err());
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cola-release-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn checked_in_release_fixtures_pass_the_format_contract() {
        for release in ["0.16.3", "0.17.1", "0.17.2"] {
            let dir = crate::repo_root().join("tests/fixtures/releases").join(release);
            assert!(
                validate_release_fixture(&dir).is_ok(),
                "the checked-in {release} release fixture must stay readable"
            );
        }
    }

    #[test]
    fn target_fixture_must_match_the_current_writer_formats() {
        let dir = crate::repo_root().join("tests/fixtures/releases/0.17.1");
        let error = validate_target_fixture(&dir).expect_err("an older fixture is not a target");
        let expected = format!(
            "sessions.json declares version 1, but this release writes {}",
            crate::state_format::SESSIONS_FORMAT.current
        );
        assert!(error.contains(&expected), "{error}");
    }

    #[test]
    fn fixture_check_refuses_a_future_state_version() {
        let dir = scratch_dir("future");
        let future = crate::state_format::SESSIONS_FORMAT.current + 1;
        std::fs::write(dir.join("sessions.json"), format!(r#"{{"version":{future}}}"#)).unwrap();
        let error = validate_release_fixture(&dir).expect_err("a future format is refused");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(error.contains("unsupported format version"), "{error}");
    }

    #[test]
    fn fixture_check_refuses_duplicate_top_level_version_keys() {
        let dir = scratch_dir("duplicate");
        std::fs::write(
            dir.join("sessions.json"),
            r#"{"version":2,"version":1,"entries":[]}"#,
        )
        .unwrap();
        let error = validate_release_fixture(&dir).expect_err("duplicate keys are refused");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(error.contains("duplicate \"version\" keys"), "{error}");
    }

    #[test]
    fn fixture_check_refuses_an_unlisted_shipped_gap_version() {
        let dir = scratch_dir("gap");
        std::fs::write(dir.join("chain_records.json"), r#"{"version":2,"records":{}}"#).unwrap();
        let error = validate_release_fixture(&dir).expect_err("an unlisted version is refused");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(error.contains("not in the shipped-version list"), "{error}");
    }

    #[test]
    fn fixture_check_refuses_a_missing_fixture_directory() {
        let dir = crate::repo_root()
            .join("tests/fixtures/releases")
            .join("does-not-exist");
        let error = validate_release_fixture(&dir).expect_err("a missing fixture is refused");
        assert!(error.contains("is missing"), "{error}");
    }
}
