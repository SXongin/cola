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

/// Feishu's message `uuid` dedupe window (one hour).
const UUID_DEDUPE_WINDOW_MS: i64 = 60 * 60 * 1000;

/// Bound one follow backend or Feishu call so a wedged connection cannot stall
/// the poll loop or a `/sync follow` reply forever.
const FOLLOW_CALL_TIMEOUT_MS: u64 = 3_000;

/// How far before a pending claim's local timestamp the history lookup still
/// accepts a notification's Feishu `create_time` (clock skew between cola and
/// the Feishu server).
const HISTORY_CLOCK_SKEW_MS: i64 = 5 * 60 * 1000;

/// One followed conversation: its directory and every thread id it has seen
/// (the baseline at enable time plus every id observed or notified since).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct FollowEntry {
    pub(crate) thread_key: ThreadKey,
    pub(crate) directory: String,
    #[serde(default)]
    pub(crate) seen: BTreeSet<String>,
    /// External ids claimed before sending and not yet confirmed delivered,
    /// mapped to the millisecond at which the claim was written. Persisted
    /// before the send so a restart retries the same idempotent UUID instead of
    /// losing the notification or posting it twice; once Feishu's UUID dedupe
    /// window expires, recovery checks the conversation history first.
    #[serde(default)]
    pub(crate) pending: BTreeMap<String, i64>,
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
    /// Serializes a notification delivery attempt with disabling following, so
    /// `/sync off` waits for an in-flight send to settle and no card can be
    /// accepted after the disabling reply.
    delivery_lock: tokio::sync::Mutex<()>,
    /// Poll cadence (ms); injectable so tests do not sleep production seconds.
    pub poll_interval_ms: AtomicU64,
    /// Bound one follow backend or Feishu call (ms); injectable for timeout
    /// tests.
    pub call_timeout_ms: AtomicU64,
}

impl SyncFlow {
    /// Load the persisted follow state from `path`, failing open on a missing
    /// or unreadable sidecar and refusing an unsupported declared version.
    pub(crate) fn open(path: PathBuf) -> anyhow::Result<Self> {
        let state = load_state(&path)?;
        Ok(Self {
            path,
            state: Mutex::new(state),
            delivery_lock: tokio::sync::Mutex::new(()),
            poll_interval_ms: AtomicU64::new(FOLLOW_POLL_INTERVAL_MS),
            call_timeout_ms: AtomicU64::new(FOLLOW_CALL_TIMEOUT_MS),
        })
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
            pending: BTreeMap::new(),
        });
        if !self.persist(&next) {
            return false;
        }
        *state = next;
        true
    }

    /// Disable following for `key`, waiting for any in-flight delivery attempt
    /// to settle first so a notification can never land after the disabling
    /// reply. Returns the removed directory and whether the removal was
    /// persisted; `None` when `key` was not following.
    pub(crate) async fn disable(&self, key: &ThreadKey) -> Option<(String, bool)> {
        let _delivery = self.delivery_lock.lock().await;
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
        let call_timeout_ms = self.call_timeout_ms.load(std::sync::atomic::Ordering::Relaxed);
        for (directory, keys) in by_directory {
            let query = SessionListQuery {
                parent: ParentFilter::RootsOnly,
                directory: Some(directory.clone()),
                limit: Some(RECENT_SESSION_WINDOW),
            };
            let what = format!("Codex follow thread list ({directory})");
            let list = match crate::bridge::bounded_call(
                &what,
                call_timeout_ms,
                handles.backend.list_sessions(query),
            )
            .await
            {
                Some(Ok(list)) => list,
                Some(Err(error)) => {
                    tracing::warn!(
                        directory = %directory,
                        "Codex follow poll could not list threads: {error}"
                    );
                    continue;
                }
                None => continue,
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
        let Some(snapshot) = self.snapshot(key) else {
            return;
        };
        let now_ms = jiff::Timestamp::now().as_millisecond();
        let call_timeout_ms = self.call_timeout_ms.load(std::sync::atomic::Ordering::Relaxed);
        let new_candidates: Vec<SessionListInfo> = observed
            .iter()
            .filter(|session| {
                is_deliverable(session, directory, &snapshot.seen, &snapshot.pending)
                    && is_external_originator(session.originator.as_deref())
            })
            .cloned()
            .collect();
        let new_ids: Vec<String> = new_candidates.iter().map(|session| session.id.clone()).collect();
        let mut to_deliver = self
            .pending_deliveries(handles, directory, observed, &snapshot, now_ms, call_timeout_ms)
            .await;
        let observed_seen: Vec<String> = observed
            .iter()
            .filter(|session| {
                !snapshot.seen.contains(&session.id) && !is_external_originator(session.originator.as_deref())
            })
            .map(|session| session.id.clone())
            .collect();
        if !self.claim_deliveries(key, &new_ids, &observed_seen, now_ms) {
            return;
        }
        to_deliver.extend(new_candidates.into_iter().map(|session| (session, None)));
        let mut seen_deliver = BTreeSet::new();
        for (session, history_since) in to_deliver {
            if !seen_deliver.insert(session.id.clone()) {
                continue;
            }
            let _delivery = self.delivery_lock.lock().await;
            if !self.is_following(key) {
                break;
            }
            let uuid = follow_notification_uuid(key, &session.id);
            if let Some(since_ms) = history_since {
                match crate::bridge::bounded_call(
                    "Codex follow history reconciliation",
                    call_timeout_ms,
                    notification_already_delivered(handles, key, &uuid, since_ms),
                )
                .await
                {
                    Some(Ok(true)) => {
                        self.confirm_delivery(key, &session.id);
                        continue;
                    }
                    Some(Ok(false)) => {}
                    Some(Err(error)) => {
                        tracing::warn!(
                            session = %session.id,
                            "Codex follow history reconciliation failed: {error}"
                        );
                        continue;
                    }
                    None => continue,
                }
            }
            let card =
                crate::feishu::card::thread_row::build_sync_notification_card(key, &session, now_ms, &uuid);
            match crate::bridge::bounded_call(
                "Codex follow notification send",
                call_timeout_ms,
                deliver_follow_card(handles, key, &card, &uuid),
            )
            .await
            {
                Some(Ok(())) => {
                    self.confirm_delivery(key, &session.id);
                }
                Some(Err(error)) => {
                    tracing::warn!(
                        session = %session.id,
                        "Codex follow notification failed: {error}"
                    );
                }
                None => {}
            }
        }
    }

    /// Recover still-pending notifications: use the current window row when
    /// present, else a bounded single-session read. Each keeps its claim
    /// timestamp so an over-one-hour claim reconciles history before resending.
    async fn pending_deliveries(
        &self,
        handles: &FlowHandles,
        directory: &str,
        observed: &[SessionListInfo],
        snapshot: &FollowSnapshot,
        now_ms: i64,
        call_timeout_ms: u64,
    ) -> Vec<(SessionListInfo, Option<i64>)> {
        let mut to_deliver = Vec::new();
        for (id, claimed_at) in &snapshot.pending {
            let history_since = (now_ms.saturating_sub(*claimed_at) >= UUID_DEDUPE_WINDOW_MS)
                .then(|| claimed_at.saturating_sub(HISTORY_CLOCK_SKEW_MS).max(0));
            if let Some(session) = observed.iter().find(|session| &session.id == id) {
                if !session.is_child() && !session.is_archived() && session.directory == directory {
                    to_deliver.push((session.clone(), history_since));
                }
                continue;
            }
            let what = format!("Codex follow pending session_info ({id})");
            match crate::bridge::bounded_call(
                &what,
                call_timeout_ms,
                handles.backend.session_info(id, Some(directory)),
            )
            .await
            {
                Some(Ok(info)) => {
                    let session = info.into_list_info();
                    if !session.is_child() && !session.is_archived() && session.directory == directory {
                        to_deliver.push((session, history_since));
                    }
                }
                Some(Err(error)) => tracing::warn!(
                    session = %id,
                    "Codex follow recovery read failed: {error}"
                ),
                None => {}
            }
        }
        to_deliver
    }

    fn snapshot(&self, key: &ThreadKey) -> Option<FollowSnapshot> {
        self.lock()
            .follows
            .iter()
            .find(|entry| &entry.thread_key == key)
            .map(|entry| FollowSnapshot {
                seen: entry.seen.clone(),
                pending: entry.pending.clone(),
            })
    }

    fn is_following(&self, key: &ThreadKey) -> bool {
        self.lock().follows.iter().any(|entry| &entry.thread_key == key)
    }

    /// Persist new pending claims and non-external seen ids before any send.
    /// Returns false when the sidecar write failed, so the caller sends nothing
    /// that a crash could leave unrecorded.
    fn claim_deliveries(
        &self,
        key: &ThreadKey,
        pending_ids: &[String],
        seen_ids: &[String],
        now_ms: i64,
    ) -> bool {
        let mut state = self.lock();
        let Some(index) = state.follows.iter().position(|entry| &entry.thread_key == key) else {
            return false;
        };
        let mut next = state.clone();
        let entry = &mut next.follows[index];
        let mut changed = false;
        for id in pending_ids {
            changed |= entry.pending.insert(id.clone(), now_ms).is_none();
        }
        for id in seen_ids {
            changed |= entry.seen.insert(id.clone());
        }
        if !changed {
            return true;
        }
        if !self.persist(&next) {
            tracing::warn!("Codex follow state could not persist pending claims; not sending");
            return false;
        }
        *state = next;
        true
    }

    /// Move a delivered pending id to the confirmed seen set and persist it.
    /// A failed persist leaves the pending claim on disk for an idempotent retry.
    fn confirm_delivery(&self, key: &ThreadKey, id: &str) {
        let mut state = self.lock();
        let Some(index) = state.follows.iter().position(|entry| &entry.thread_key == key) else {
            return;
        };
        let mut next = state.clone();
        let entry = &mut next.follows[index];
        let mut changed = entry.pending.remove(id).is_some();
        changed |= entry.seen.insert(id.to_string());
        if !changed {
            return;
        }
        if !self.persist(&next) {
            tracing::warn!(
                session = %id,
                "Codex follow delivery could not be persisted; the pending claim stays for an idempotent retry"
            );
            return;
        }
        *state = next;
    }
}

#[derive(Debug, Clone)]
struct FollowSnapshot {
    seen: BTreeSet<String>,
    pending: BTreeMap<String, i64>,
}

fn is_deliverable(
    session: &SessionListInfo,
    directory: &str,
    seen: &BTreeSet<String>,
    pending: &BTreeMap<String, i64>,
) -> bool {
    !seen.contains(&session.id)
        && !pending.contains_key(&session.id)
        && !session.is_child()
        && !session.is_archived()
        && session.directory == directory
}

/// A deterministic Feishu message-dedupe UUID (≤50 chars) for one followed
/// thread's notification: retries in a later poll or after a restart reuse it,
/// so Feishu's 1-hour UUID dedupe window prevents a second card.
pub(crate) fn follow_notification_uuid(key: &ThreadKey, thread_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"cola-codex-sync-follow:");
    hasher.update(key.chat_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(key.thread_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(thread_id.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::from("cola-sync-");
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn load_state(path: &std::path::Path) -> anyhow::Result<SyncFile> {
    Ok(
        match crate::bridge::sidecar::read_versioned(path, "Codex sync follow state") {
            crate::bridge::sidecar::VersionedRead::Missing
            | crate::bridge::sidecar::VersionedRead::Unreadable
            | crate::bridge::sidecar::VersionedRead::Corrupt => SyncFile::default(),
            crate::bridge::sidecar::VersionedRead::Unsupported(version) => {
                anyhow::bail!(
                    "{} declares unsupported format version {version} (this build writes {}); \
                 refusing to read it as version 0",
                    path.display(),
                    crate::state::STATE_FORMAT_VERSION
                );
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
        },
    )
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

/// Whether the conversation history already holds this follow notification
/// (identified by its deterministic uuid marker), used only after Feishu's
/// one-hour uuid dedupe window has elapsed.
async fn notification_already_delivered(
    handles: &FlowHandles,
    key: &ThreadKey,
    uuid: &str,
    since_ms: i64,
) -> crate::error::Result<bool> {
    let containers: Vec<(&str, &str)> = if key.thread_id != key.chat_id {
        vec![("thread", key.thread_id.as_str()), ("chat", key.chat_id.as_str())]
    } else {
        vec![("chat", key.chat_id.as_str())]
    };
    let mut any_ok = false;
    let mut last_error = None;
    for (container_type, container_id) in containers {
        match handles
            .platform
            .has_bot_message_with_marker(container_type, container_id, uuid, since_ms)
            .await
        {
            Ok(true) => return Ok(true),
            Ok(false) => any_ok = true,
            Err(error) => last_error = Some(error),
        }
    }
    if let Some(error) = last_error {
        return Err(error);
    }
    if any_ok {
        Ok(false)
    } else {
        Err(crate::error::BridgeError::Feishu(
            "follow reconciliation read failed".to_string(),
        ))
    }
}

async fn deliver_follow_card(
    handles: &FlowHandles,
    key: &ThreadKey,
    card: &serde_json::Value,
    uuid: &str,
) -> crate::error::Result<()> {
    if key.thread_id != key.chat_id
        && let Some(anchor) =
            crate::bridge::pollers::resolve_topic_anchor(&handles.sessions, &handles.platform, key).await
    {
        handles.platform.reply_card_with_uuid(&anchor, card, uuid).await?;
        return Ok(());
    }
    handles
        .platform
        .send_card_with_uuid("chat_id", &key.chat_id, card, uuid)
        .await?;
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
            .await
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
    let timeout_ms = handles
        .sync
        .call_timeout_ms
        .load(std::sync::atomic::Ordering::Relaxed);
    let list = match crate::bridge::bounded_call(
        "Codex sync follow baseline",
        timeout_ms,
        handles.flow.backend.list_sessions(query),
    )
    .await
    {
        Some(Ok(list)) => list,
        Some(Err(error)) => {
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
        None => {
            handles
                .flow
                .platform
                .reply_text(
                    message_id,
                    &format!("⚠️ 读取当前目录的 Codex 会话列表超时（目录 `{directory}`），请稍后重试。"),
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
                &format!("⚠️ 未能开启 Codex 新会话跟随：保存跟随状态失败（目录 `{directory}`）。"),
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
    let Some((directory, saved)) = handles.sync.disable(thread_key).await else {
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
