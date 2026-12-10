//! Gone Directory (#864): the predicate for a Project path that is
//! definitively absent, and the bounded sweep a card render uses to mark one.
//!
//! The definition is narrow: `metadata` answering "exists but is not a
//! directory", or "not found / not a directory", is gone; every other error —
//! permission denied, a transient I/O failure, a symlink loop — is **unknown**
//! and treated as live, so a filesystem hiccup can never delete a user's
//! mapping. The sweep is one blocking pass, capped and bounded by the render's
//! deadline (ADR-0046/0052); a path past either is simply not marked.

use std::collections::BTreeSet;
use std::time::Duration;

use tokio::time::Instant;

/// How many distinct directories one card render may stat. The Recent
/// Directories union is small in practice; the cap keeps a pathological store
/// from holding a card open on the blocking pool.
pub(crate) const SWEEP_CAP: usize = 256;

/// The text send path's own budget for the sweep (a command reply has no
/// click deadline to ride).
pub(crate) const SWEEP_BUDGET: Duration = Duration::from_secs(2);

/// Whether `directory` is a **Gone Directory**: definitively absent, or no
/// longer a directory. Every other error is unknown and reads as live.
pub(crate) fn is_gone(directory: &str) -> bool {
    match std::fs::metadata(directory) {
        Ok(metadata) => !metadata.is_dir(),
        // A dangling symlink reads NotFound; a file in the path's place reads
        // NotADirectory. Both are definitively gone.
        Err(error) => matches!(
            error.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        ),
    }
}

/// The blocking half: stat up to [`SWEEP_CAP`] distinct directories and return
/// the gone ones. Order is irrelevant to the caller (`BTreeSet`).
fn sweep_blocking(dirs: Vec<String>) -> BTreeSet<String> {
    dirs.into_iter()
        .take(SWEEP_CAP)
        .filter(|directory| is_gone(directory))
        .collect()
}

/// The card render's sweep: one blocking pass bounded by `deadline`.
///
/// `None` means the pass could not finish — the deadline expired or the
/// blocking task failed to join. Callers that only mark rows treat that as
/// "nothing marked"; the cleanup's confirm treats it as a refusal, because a
/// stat that never answered is not evidence a directory came back.
pub(crate) async fn sweep_within(dirs: Vec<String>, deadline: Instant) -> Option<BTreeSet<String>> {
    if dirs.is_empty() {
        return Some(BTreeSet::new());
    }
    match tokio::time::timeout_at(
        deadline,
        tokio::task::spawn_blocking(move || sweep_blocking(dirs)),
    )
    .await
    {
        Ok(Ok(gone)) => Some(gone),
        Ok(Err(error)) => {
            tracing::warn!("gone-directory sweep failed to run: {error}");
            None
        }
        Err(_) => None,
    }
}

/// The text send path's sweep: [`sweep_within`] with [`SWEEP_BUDGET`], falling
/// back to "nothing marked" when it cannot finish.
pub(crate) async fn sweep_for_render(dirs: Vec<String>) -> BTreeSet<String> {
    sweep_within(dirs, Instant::now() + SWEEP_BUDGET)
        .await
        .unwrap_or_default()
}

/// The click path's single-directory check, bounded by the click's deadline.
/// A bounded-out or failed stat is unknown, so it reads as live and the click
/// proceeds; the card's mark was only ever advisory.
pub(crate) async fn is_gone_within(directory: &str, deadline: Instant) -> bool {
    let owned = directory.to_string();
    match tokio::time::timeout_at(deadline, tokio::task::spawn_blocking(move || is_gone(&owned))).await {
        Ok(Ok(gone)) => gone,
        _ => false,
    }
}
