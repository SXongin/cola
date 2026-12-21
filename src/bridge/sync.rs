//! Codex thread follow state and the `/sync` poller.
//!
//! `/sync follow` records a bounded baseline for one Feishu conversation's
//! current project directory. The poller re-reads the same bounded recent
//! window and sends one adoption card for each Desktop/CLI thread that appears
//! after the baseline. The baseline and the ids already delivered live in a
//! versioned sidecar beside `sessions.json`, so a restart neither repeats a
//! notification nor forgets that following is on. A poll never mutates the
//! Session Mapping — only a click on the card's adopt button adopts it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;

use serde::{Deserialize, Serialize};

use crate::backend::types::{ParentFilter, SessionListInfo, SessionListQuery};
use crate::bridge::command::Command;
use crate::bridge::display::{OriginatorClass, classify_originator};
use crate::bridge::handles::{CommandHandles, FlowHandles};
use crate::config::{ClientKind, ThreadKey};
use crate::feishu::card::list_notice::RECENT_SESSION_WINDOW;

/// How often the follow poller re-reads the bounded recent window.
pub(crate) const FOLLOW_POLL_INTERVAL_MS: u64 = 8_000;

/// One followed conversation: its directory and every thread id it has seen
/// (the baseline at enable time plus every id observed or notified since).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct FollowEntry {
    pub(crate) thread_key: ThreadKey,
    pub(crate) directory: String,
    #[serde(default)]
    pub(crate) seen: BTreeSet<String>,
}

/// The persisted sidecar shape.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SyncFile {
    version: u32,
    #[serde(default)]
    follows: Vec<FollowEntry>,
}

impl Default for SyncFile {
    fn default() -> Self {
        Self {
            version: crate::state::STATE_FORMAT_VERSION,
            follows: Vec::new(),
        }
    }
}

/// The status line `/sync follow` and `/sync off` report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FollowStatus {
    pub directory: String,
    pub baseline: usize,
}

/// The followed-thread state and the background poller.
pub struct SyncFlow {
    path: PathBuf,
    state: Mutex<SyncFile>,
    /// Poll cadence (ms); injectable so tests do not sleep production seconds.
    pub poll_interval_ms: AtomicU64,
}

impl SyncFlow {
    /// Load the persisted follow state from `path`, failing open on a missing
    /// or unreadable sidecar and logging an unsupported version.
    pub(crate) fn open(path: PathBuf) -> Self {
        let state = load_state(&path);
        Self {
            path,
            state: Mutex::new(state),
            poll_interval_ms: AtomicU64::new(FOLLOW_POLL_INTERVAL_MS),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SyncFile> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn persist(&self, state: &SyncFile) -> bool {
        let empty = state.follows.is_empty();
        crate::bridge::sidecar::store(&self.path, "Codex sync follow state", state, empty)
    }

    /// The follow status for `key`, if following is enabled.
    pub(crate) fn status(&self, key: &ThreadKey) -> Option<FollowStatus> {
        self.lock()
            .follows
            .iter()
            .find(|entry| &entry.thread_key == key)
            .map(|entry| FollowStatus {
                directory: entry.directory.clone(),
                baseline: entry.seen.len(),
            })
    }

    /// Enable following for `key` in `directory`, starting from `baseline`.
    /// Returns whether the new state was persisted.
    pub(crate) fn enable(&self, key: &ThreadKey, directory: String, baseline: &[String]) -> bool {
        let mut state = self.lock();
        let mut next = state.clone();
        next.follows.retain(|entry| &entry.thread_key != key);
        next.follows.push(FollowEntry {
            thread_key: key.clone(),
            directory,
            seen: baseline.iter().cloned().collect(),
        });
        if !self.persist(&next) {
            return false;
        }
        *state = next;
        true
    }

    /// Disable following for `key`. Returns the removed directory and whether
    /// the removal was persisted; `None` when `key` was not following.
    pub(crate) fn disable(&self, key: &ThreadKey) -> Option<(String, bool)> {
        let mut state = self.lock();
        let index = state.follows.iter().position(|entry| &entry.thread_key == key)?;
        let mut next = state.clone();
        let removed = next.follows.remove(index);
        let persisted = self.persist(&next);
        *state = next;
        Some((removed.directory, persisted))
    }

    /// The background poll loop: one bounded recent query per followed
    /// directory per tick, only on an attached Codex client.
    pub(crate) async fn poll_loop(&self, handles: &FlowHandles) -> crate::error::Result<()> {
        let mut poll = crate::bridge::poll::PollLoop::new(&self.poll_interval_ms, "Codex thread follow sync");
        poll.poll(
            || is_codex_thread_client(&*handles.backend) && !handles.backend.base_url().is_empty(),
            move || async move {
                self.poll_once(handles).await;
                Ok(())
            },
        )
        .await
    }

    /// One poll pass: re-read each followed directory's bounded recent roots
    /// and notify once for each newly-observed Desktop/CLI thread.
    pub(crate) async fn poll_once(&self, handles: &FlowHandles) {
        if !is_codex_thread_client(&*handles.backend) {
            return;
        }
        let by_directory = self.followed_directories();
        for (directory, keys) in by_directory {
            let query = SessionListQuery {
                parent: ParentFilter::RootsOnly,
                directory: Some(directory.clone()),
                limit: Some(RECENT_SESSION_WINDOW),
            };
            let list = match handles.backend.list_sessions(query).await {
                Ok(list) => list,
                Err(error) => {
                    tracing::warn!(
                        directory = %directory,
                        "Codex follow poll could not list threads: {error}"
                    );
                    continue;
                }
            };
            let observed = dedupe_by_id(list.sessions);
            for key in keys {
                self.poll_key(handles, &key, &directory, &observed).await;
            }
        }
    }

    fn followed_directories(&self) -> BTreeMap<String, Vec<ThreadKey>> {
        let mut by_directory: BTreeMap<String, Vec<ThreadKey>> = BTreeMap::new();
        for entry in &self.lock().follows {
            by_directory
                .entry(entry.directory.clone())
                .or_default()
                .push(entry.thread_key.clone());
        }
        by_directory
    }

    async fn poll_key(
        &self,
        handles: &FlowHandles,
        key: &ThreadKey,
        directory: &str,
        observed: &[SessionListInfo],
    ) {
        let Some(seen) = self.seen_for(key) else {
            return;
        };
        let now_ms = jiff::Timestamp::now().as_millisecond();
        let candidates: Vec<SessionListInfo> = observed
            .iter()
            .filter(|session| {
                !seen.contains(&session.id)
                    && !session.is_child()
                    && !session.is_archived()
                    && session.directory == directory
                    && is_external_originator(session.originator.as_deref())
            })
            .cloned()
            .collect();
        let mut delivered = BTreeSet::new();
        for session in candidates {
            if self.seen_for(key).is_none() {
                break;
            }
            let card = crate::feishu::card::thread_row::build_sync_notification_card(key, &session, now_ms);
            match deliver_follow_card(handles, key, &card).await {
                Ok(()) => {
                    delivered.insert(session.id.clone());
                }
                Err(error) => {
                    tracing::warn!(
                        session = %session.id,
                        "Codex follow notification failed: {error}"
                    );
                }
            }
        }
        self.record_observed(key, observed, &delivered);
    }

    fn seen_for(&self, key: &ThreadKey) -> Option<BTreeSet<String>> {
        self.lock()
            .follows
            .iter()
            .find(|entry| &entry.thread_key == key)
            .map(|entry| entry.seen.clone())
    }

    /// Record every observed id that is either not an external thread or was
    /// actually notified this pass. A failed notification stays unseen so the
    /// next poll retries it.
    fn record_observed(&self, key: &ThreadKey, observed: &[SessionListInfo], delivered: &BTreeSet<String>) {
        let mut state = self.lock();
        let Some(entry) = state.follows.iter_mut().find(|entry| &entry.thread_key == key) else {
            return;
        };
        let mut changed = false;
        for session in observed {
            let record =
                !is_external_originator(session.originator.as_deref()) || delivered.contains(&session.id);
            if record {
                changed |= entry.seen.insert(session.id.clone());
            }
        }
        if changed {
            let next = state.clone();
            if !self.persist(&next) {
                tracing::warn!("Codex follow state could not be persisted after a poll");
            }
        }
    }
}

fn load_state(path: &std::path::Path) -> SyncFile {
    match crate::bridge::sidecar::read_versioned(path, "Codex sync follow state") {
        crate::bridge::sidecar::VersionedRead::Missing
        | crate::bridge::sidecar::VersionedRead::Unreadable
        | crate::bridge::sidecar::VersionedRead::Corrupt => SyncFile::default(),
        crate::bridge::sidecar::VersionedRead::Unsupported(version) => {
            tracing::error!(
                "{} declares unsupported format version {version} (this build writes {}); \
                 refusing to read it as version 0",
                path.display(),
                crate::state::STATE_FORMAT_VERSION
            );
            SyncFile::default()
        }
        crate::bridge::sidecar::VersionedRead::Legacy(raw)
        | crate::bridge::sidecar::VersionedRead::Current(raw)
        | crate::bridge::sidecar::VersionedRead::Previous(raw) => serde_json::from_str::<SyncFile>(&raw)
            .unwrap_or_else(|error| {
                tracing::warn!(
                    "could not parse {} ({error}); starting with an empty Codex sync follow state",
                    path.display()
                );
                SyncFile::default()
            }),
    }
}

fn dedupe_by_id(sessions: Vec<SessionListInfo>) -> Vec<SessionListInfo> {
    let mut seen = std::collections::HashSet::new();
    sessions
        .into_iter()
        .filter(|session| seen.insert(session.id.clone()))
        .collect()
}

/// Whether `backend` is a Codex-shaped client: `/sync` also accepts the
/// mock's Codex-capability shape, whose `client_kind()` stays the default.
pub(crate) fn is_codex_thread_client(backend: &dyn crate::backend::Backend) -> bool {
    backend.client_kind() == ClientKind::Codex || backend.tracks_thread_provider()
}

/// Whether the originator marks a thread created outside cola by Desktop or
/// the CLI. Cola-created threads and unknown sources are never notified.
pub(crate) fn is_external_originator(originator: Option<&str>) -> bool {
    matches!(
        originator.map(classify_originator),
        Some(OriginatorClass::Desktop | OriginatorClass::Cli)
    )
}

async fn deliver_follow_card(
    handles: &FlowHandles,
    key: &ThreadKey,
    card: &serde_json::Value,
) -> crate::error::Result<()> {
    if key.thread_id != key.chat_id
        && let Some(anchor) =
            crate::bridge::pollers::resolve_topic_anchor(&handles.sessions, &handles.platform, key).await
    {
        handles.platform.reply_card(&anchor, card).await?;
        return Ok(());
    }
    handles.platform.send_card("chat_id", &key.chat_id, card).await?;
    Ok(())
}

/// What `/sync` should do for a Codex client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncAction {
    /// `/sync` — the recent Codex thread discovery card.
    Card,
    /// `/sync follow` — toggle following the current project directory.
    Follow,
    /// `/sync off` — stop following notifications.
    Off,
}

/// Parse the `/sync` argument grammar (card, follow toggle, off).
pub fn parse_sync_command(arg: Option<&str>) -> Command {
    match arg.map(str::to_ascii_lowercase).as_deref() {
        None => Command::Sync(SyncAction::Card),
        Some("follow") => Command::Sync(SyncAction::Follow),
        Some("off") => Command::Sync(SyncAction::Off),
        Some(_) => Command::Help(Some("sync".into())),
    }
}

/// `/sync [follow|off]` — Codex thread discovery and follow (issue #1441).
pub(crate) async fn handle_sync_action(
    handles: &CommandHandles,
    thread_key: &ThreadKey,
    action: SyncAction,
    message_id: &str,
) -> crate::error::Result<()> {
    let backend = &handles.flow.backend;
    if !crate::bridge::sync::is_codex_thread_client(&**backend) {
        handles
            .flow
            .platform
            .reply_text(
                message_id,
                &format!(
                    "当前 Agent Client（{}）不提供 Codex 线程同步，`/sync` 不可用。",
                    backend.client_name()
                ),
            )
            .await?;
        return Ok(());
    }
    match action {
        SyncAction::Card => {
            crate::feishu::card::command::send_switch_card(
                handles,
                thread_key,
                "",
                crate::feishu::card::session::SwitchScope::Directory,
                message_id,
            )
            .await?;
        }
        SyncAction::Follow => {
            toggle_sync_follow(handles, thread_key, message_id).await?;
        }
        SyncAction::Off => {
            stop_sync_follow(handles, thread_key, message_id).await?;
        }
    }
    Ok(())
}

/// `/sync follow`: disable when already following, else baseline the current
/// project directory's bounded recent window and enable following there.
async fn toggle_sync_follow(
    handles: &CommandHandles,
    thread_key: &ThreadKey,
    message_id: &str,
) -> crate::error::Result<()> {
    if let Some(status) = handles.sync.status(thread_key) {
        let baseline = status.baseline;
        let (directory, saved) = handles
            .sync
            .disable(thread_key)
            .unwrap_or((status.directory, true));
        let prefix = if saved {
            "已关闭 Codex 新会话跟随"
        } else {
            "已关闭本次运行的 Codex 新会话跟随（保存失败，重启后可能恢复）"
        };
        handles
            .flow
            .platform
            .reply_text(
                message_id,
                &format!("{prefix}（目录 `{directory}` · 基线 {baseline} 个会话）。"),
            )
            .await?;
        return Ok(());
    }
    let directory = handles.current_project_directory(thread_key).await;
    let query = crate::backend::types::SessionListQuery {
        parent: crate::backend::types::ParentFilter::RootsOnly,
        directory: Some(directory.clone()),
        limit: Some(crate::feishu::card::list_notice::RECENT_SESSION_WINDOW),
    };
    let list = match handles.flow.backend.list_sessions(query).await {
        Ok(list) => list,
        Err(error) => {
            handles
                .flow
                .platform
                .reply_text(
                    message_id,
                    &format!("⚠️ 无法读取当前目录的 Codex 会话列表：{error}"),
                )
                .await?;
            return Ok(());
        }
    };
    let baseline: Vec<String> = list.sessions.into_iter().map(|session| session.id).collect();
    let count = baseline.iter().collect::<std::collections::HashSet<_>>().len();
    if !handles.sync.enable(thread_key, directory.clone(), &baseline) {
        handles
            .flow
            .platform
            .reply_text(
                message_id,
                &format!("⚠️ 已开启 Codex 新会话跟随，但保存失败（重启后会丢失）：目录 `{directory}`"),
            )
            .await?;
        return Ok(());
    }
    handles
        .flow
        .platform
        .reply_text(
            message_id,
            &format!(
                "✅ 已开启 Codex 新会话跟随（目录 `{directory}` · 基线 {count} 个会话）。\nDesktop/CLI 新建线程时会通知一次；点「接管」才会切换当前会话，`/sync off` 关闭。"
            ),
        )
        .await?;
    Ok(())
}

/// `/sync off`: stop following for this conversation.
async fn stop_sync_follow(
    handles: &CommandHandles,
    thread_key: &ThreadKey,
    message_id: &str,
) -> crate::error::Result<()> {
    let Some((directory, saved)) = handles.sync.disable(thread_key) else {
        handles
            .flow
            .platform
            .reply_text(message_id, "当前没有开启 Codex 新会话跟随。")
            .await?;
        return Ok(());
    };
    let text = if saved {
        format!("已关闭 Codex 新会话跟随（目录 `{directory}`）。")
    } else {
        format!("⚠️ 已关闭本次运行的 Codex 新会话跟随（目录 `{directory}`），但保存失败：重启后可能恢复。")
    };
    handles.flow.platform.reply_text(message_id, &text).await?;
    Ok(())
}
