//! `/dir clean` — the Gone Directory reference cleanup (#864, ADR-0130).
//!
//! One text command, no card: a preview pass and `--yes` to apply. The
//! candidate set is the store's own references (this client's mappings plus its
//! Pending Sessions); a directory only the server's session list carries has
//! nothing to clean and is never stat'd. The stat pass is one blocking pass
//! bounded by [`CLEAN_STAT_BUDGET`], and `--yes` removes the set in one
//! mutation and one write through `FlowHandles::forget_directories`.

use std::collections::BTreeSet;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use tokio::sync::Semaphore;

use crate::bridge::handles::CommandHandles;

/// How long the preview/apply stat pass may take. A command has no 3 s card
/// ack budget, so this is the user's patience bound on a stalled mount: a pass
/// that cannot finish answers and changes nothing.
pub(crate) const CLEAN_STAT_BUDGET: Duration = Duration::from_secs(5);

/// How many stat passes may occupy blocking-pool workers at once. A stalled
/// mount cannot cancel its blocking `stat` — the timeout only stops waiting —
/// so the permit is held by the worker until the call returns. Past this many,
/// a new `/dir clean` refuses instead of parking another thread; repeated
/// commands can therefore never exhaust the blocking pool.
static STAT_SLOTS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(4)));

/// How many paths the preview lists before it clips with `等 N 个`.
const PREVIEW_PATHS: usize = 10;

const CLEAN_NONE: &str = "没有需要清理的项。";
const CLEAN_TIMEOUT: &str = "检查目录超时，未做任何修改；请稍后重试。";
const CLEAN_FAILED: &str = "清理失败，引用未删除；请稍后重试。";

/// The Gone Directory predicate (#864, ADR-0130): definitively absent, or
/// present but no longer a directory. Every other error — permission denied, a
/// transient I/O failure, a symlink loop — is **unknown** and reads as live, so
/// a filesystem hiccup can never delete a mapping.
///
/// This is the one predicate: the #450 prompt check calls it too, so the two
/// paths cannot drift.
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

/// One bounded blocking pass over `dirs`, returning the gone ones sorted.
/// `None` means the pass did not finish (the budget expired, no worker slot was
/// free, or the blocking task failed to join): the caller must not read that as
/// "nothing is gone".
async fn gone_directories(dirs: Vec<String>) -> Option<Vec<String>> {
    gone_directories_with(dirs, CLEAN_STAT_BUDGET, STAT_SLOTS.clone()).await
}

/// [`gone_directories`] with the budget and slot pool explicit, so a test can
/// exercise the refusal without touching the process-wide pool.
pub(crate) async fn gone_directories_with(
    dirs: Vec<String>,
    budget: Duration,
    slots: Arc<Semaphore>,
) -> Option<Vec<String>> {
    if dirs.is_empty() {
        return Some(Vec::new());
    }
    let Ok(permit) = slots.try_acquire_owned() else {
        tracing::warn!("the gone-directory stat pass has no free worker slot; refusing");
        return None;
    };
    let task = tokio::task::spawn_blocking(move || {
        // Held until the stat returns, even if the caller already timed out and
        // dropped the join handle: that is what bounds the parked workers.
        let _permit = permit;
        let mut gone: Vec<String> = dirs.into_iter().filter(|dir| is_gone(dir)).collect();
        gone.sort();
        gone
    });
    match tokio::time::timeout(budget, task).await {
        Ok(Ok(gone)) => Some(gone),
        Ok(Err(error)) => {
            tracing::warn!("the gone-directory stat pass failed to run: {error}");
            None
        }
        Err(_) => {
            tracing::warn!(
                "the gone-directory stat pass did not finish within {budget:?}; \
                 its blocking stat keeps its worker slot until it returns"
            );
            None
        }
    }
}

/// Entry point for `/dir clean` (preview) and `/dir clean --yes` (apply).
pub(crate) async fn run(handles: &CommandHandles, message_id: &str, apply: bool) -> crate::error::Result<()> {
    let candidates = {
        let store = handles.flow.sessions.store.lock().await;
        store.cleanup_directories()
    };
    let Some(gone) = gone_directories(candidates).await else {
        return reply(handles, message_id, CLEAN_TIMEOUT).await;
    };
    if gone.is_empty() {
        return reply(handles, message_id, CLEAN_NONE).await;
    }
    let gone: BTreeSet<String> = gone.into_iter().collect();
    if !apply {
        let (mappings, pendings) = {
            let records = handles.flow.sessions.store.lock().await.gone_records(&gone);
            (records.entries.len(), records.pendings.len())
        };
        if mappings == 0 && pendings == 0 {
            // The directories are gone but their records were already removed
            // (a concurrent cleanup, or a preview racing an apply).
            return reply(handles, message_id, CLEAN_NONE).await;
        }
        let text = preview_text(&gone, mappings, pendings);
        return reply(handles, message_id, &text).await;
    }
    match handles.flow.forget_directories(&gone).await {
        Ok(Some((entries, pendings))) if !entries.is_empty() || !pendings.is_empty() => {
            let directories: BTreeSet<&str> = entries
                .iter()
                .map(|entry| entry.directory.as_str())
                .chain(pendings.iter().map(|pending| pending.directory.as_str()))
                .collect();
            let text = result_text(entries.len(), pendings.len(), directories.len());
            reply(handles, message_id, &text).await
        }
        // Nothing was left to remove by the time the write ran: another action
        // (or a directory that came back) already took the set away.
        Ok(_) => reply(handles, message_id, CLEAN_NONE).await,
        Err(error) => {
            tracing::warn!("gone-directory cleanup failed: {error}");
            reply(handles, message_id, CLEAN_FAILED).await
        }
    }
}

/// `Platform::reply_text` answers the new message id; this command has no use
/// for it.
async fn reply(handles: &CommandHandles, message_id: &str, text: &str) -> crate::error::Result<()> {
    handles
        .flow
        .platform
        .reply_text(message_id, text)
        .await
        .map(|_| ())
}

fn preview_text(gone: &BTreeSet<String>, mappings: usize, pendings: usize) -> String {
    let mut text = format!(
        "发现 {} 个失效目录，共 {} 条映射、{} 个 Pending：",
        gone.len(),
        mappings,
        pendings
    );
    for (index, directory) in gone.iter().enumerate() {
        if index == PREVIEW_PATHS {
            text.push_str(&format!("\n…等 {} 个", gone.len() - PREVIEW_PATHS));
            break;
        }
        text.push_str(&format!("\n- `{directory}`"));
    }
    text.push_str(
        "\n\n发送 `/dir clean --yes` 清理。只删除 cola 的引用：不删除文件、不运行 git、\
         不删除服务端会话；服务端会话仍可用 `/switch` 接管。",
    );
    text
}

fn result_text(mappings: usize, pendings: usize, directories: usize) -> String {
    format!(
        "已清理 {mappings} 条映射、{pendings} 个 Pending（{directories} 个失效目录）。\n\
         只删除 cola 的引用：文件、git 元数据和服务端会话不受影响；\
         服务端会话仍可用 `/switch` 接管。"
    )
}
