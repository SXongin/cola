//! Gone Directory (#864): the predicate for a Project path that is
//! definitively absent, and the bounded sweep a card render uses to mark one.
//!
//! The definition is narrow: `metadata` answering "exists but is not a
//! directory", or "not found / not a directory", is gone; every other error —
//! permission denied, a transient I/O failure, a symlink loop — is **unknown**
//! and treated as live, so a filesystem hiccup can never delete a user's
//! mapping. The sweep is one blocking pass, bounded by the render's deadline;
//! every stored directory is checked, server-only rows past [`SWEEP_CAP`] not.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

/// How many SERVER-ONLY directories one card render may stat on top of the
/// store's own. Every stored directory is always checked — its record is what
/// the cleanup acts on — so this cap only bounds the rows the card shows but
/// the cleanup would not touch.
pub(crate) const SWEEP_CAP: usize = 256;

/// How many sweeps may occupy blocking-pool threads at once. A timed-out sweep
/// cannot be cancelled (a stalled mount leaves its worker parked), so this
/// bounds the accumulation: past it a render simply does not mark rows.
static SWEEP_SLOTS: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
    std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(32)));

/// The text send path's own budget for the sweep (no click deadline).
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

/// A stable digest of a directory set (#864): the confirmation carries it so a
/// same-size swap (one directory recovered, another newly gone) still reports a
/// changed list. FNV-1a over the sorted paths, NUL-separated.
pub(crate) fn set_digest(dirs: &BTreeSet<String>) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for directory in dirs {
        for byte in directory.as_bytes().iter().copied().chain(std::iter::once(0)) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x100_0000_01b3);
        }
    }
    hash
}

/// The blocking half: stat every directory until `deadline`, returning the gone
/// ones. The check between stats stops a slow pass even though the caller's
/// timeout cannot cancel it.
fn sweep_blocking(dirs: Vec<String>, deadline: Instant) -> BTreeSet<String> {
    let mut gone = BTreeSet::new();
    for directory in dirs {
        if Instant::now() >= deadline {
            break;
        }
        if is_gone(&directory) {
            gone.insert(directory);
        }
    }
    gone
}

/// The card render's sweep: one blocking pass bounded by `deadline`.
///
/// `None` means the pass could not finish — the deadline expired, no sweep slot
/// was free, or the blocking task failed to join. Marking treats that as
/// "nothing marked"; the cleanup's confirm treats it as a refusal: an unanswered
/// stat is not evidence a directory came back.
pub(crate) async fn sweep_within(dirs: Vec<String>, deadline: Instant) -> Option<BTreeSet<String>> {
    if dirs.is_empty() {
        return Some(BTreeSet::new());
    }
    if Instant::now() >= deadline {
        return None;
    }
    let Ok(permit) = SWEEP_SLOTS.clone().try_acquire_owned() else {
        return None;
    };
    match tokio::time::timeout_at(
        deadline,
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            sweep_blocking(dirs, deadline)
        }),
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

/// The click path's single-directory check, bounded by the click's deadline and
/// by the same worker slots as a sweep. `None` means the stat could not answer
/// (deadline, no free slot, join failure) — unknown, never live; the guard
/// refuses the click rather than acting on a directory it could not check.
pub(crate) async fn is_gone_within(directory: &str, deadline: Instant) -> Option<bool> {
    if Instant::now() >= deadline {
        return None;
    }
    let Ok(permit) = SWEEP_SLOTS.clone().try_acquire_owned() else {
        return None;
    };
    let owned = directory.to_string();
    match tokio::time::timeout_at(
        deadline,
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            is_gone(&owned)
        }),
    )
    .await
    {
        Ok(Ok(gone)) => Some(gone),
        _ => None,
    }
}
