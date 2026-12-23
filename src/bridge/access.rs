//! The Access List and the Host gate (ADR-0035).
//!
//! The personal-machine model admits exactly one Principal — the Host, named
//! once by a Claim. Every inbound message and card action resolves its
//! Principal and is authorized against this store before cola acts.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The persisted, machine-local record of admitted Principals. In the
/// personal-machine model it holds exactly one entry: the Host. A missing or
/// unreadable file means the bot is unclaimed (deny everything but the Claim).
#[derive(Debug)]
pub struct AccessList {
    path: PathBuf,
    host: Option<String>,
    /// The declared version this build refused to interpret, if any. It is
    /// sticky for the process: a claim must never write over the file.
    unsupported: Option<String>,
}

/// The on-disk shape. ADR-0091: the current `STATE_FORMAT_VERSION`. It is deliberately **not**
/// client-scoped — the Access List names the Host, not a Session — but it still
/// carries a format version like every durable file.
#[derive(Debug, Default, Serialize, Deserialize)]
struct AccessFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    host: Option<String>,
}

impl AccessList {
    /// Load the list from `path`, migrating a version-0 file once in the
    /// current form (ADR-0091). An absent, unreadable, or malformed file is an
    /// unclaimed list — never an error: a broken store must fail closed. A
    /// declared value that is not exactly 0 or the current integer is refused
    /// loudly and left untouched.
    pub fn load(path: &Path) -> Self {
        Self::read(path, true)
    }

    /// [`Self::load`] without the one-time migration, for read-only callers
    /// such as `cola status` (ADR-0081: a read-only command does not write
    /// state). A version-0 file still reads as version 0.
    pub(crate) fn load_read_only(path: &Path) -> Self {
        Self::read(path, false)
    }

    fn read(path: &Path, migrate: bool) -> Self {
        let raw = std::fs::read_to_string(path).ok();
        let value = raw
            .as_deref()
            .and_then(|data| serde_json::from_str::<serde_json::Value>(data).ok());
        let mut legacy = false;
        let mut unsupported = None;
        let host = match value.as_ref() {
            Some(value) => {
                let declared =
                    crate::bridge::sidecar::classify_raw_version(raw.as_deref().unwrap_or_default(), value);
                match &declared {
                    crate::bridge::sidecar::DeclaredVersion::Unsupported(declared) => {
                        tracing::error!(
                            "{} declares unsupported format version {declared} (this build writes {}); \
                             refusing to read it as version 0",
                            path.display(),
                            crate::state::STATE_FORMAT_VERSION
                        );
                        unsupported = Some(declared.clone());
                        None
                    }
                    crate::bridge::sidecar::DeclaredVersion::Legacy
                    | crate::bridge::sidecar::DeclaredVersion::Current
                    | crate::bridge::sidecar::DeclaredVersion::Previous => {
                        match serde_json::from_value::<AccessFile>(value.clone()) {
                            Ok(file) => {
                                legacy =
                                    !matches!(&declared, crate::bridge::sidecar::DeclaredVersion::Current);
                                file.host
                            }
                            Err(_) => None,
                        }
                    }
                }
            }
            None => None,
        };
        let list = Self {
            path: path.to_path_buf(),
            host,
            unsupported,
        };
        if legacy && migrate {
            // The one eager rewrite (ADR-0091), atomic so a crash cannot
            // truncate the Host entry to an unclaimed file. Re-read under the
            // update lock: a reset or claim that completed after our first
            // read must not be overwritten by this stale snapshot.
            match AccessLock::acquire(path) {
                Ok(_lock) => {
                    let current_raw = std::fs::read_to_string(path).ok();
                    let current_value = current_raw
                        .as_deref()
                        .and_then(|data| serde_json::from_str::<serde_json::Value>(data).ok());
                    let still_legacy =
                        current_raw
                            .as_deref()
                            .zip(current_value.as_ref())
                            .is_some_and(|(raw, value)| {
                                matches!(
                                    crate::bridge::sidecar::classify_raw_version(raw, value),
                                    crate::bridge::sidecar::DeclaredVersion::Legacy
                                        | crate::bridge::sidecar::DeclaredVersion::Previous
                                )
                            });
                    if still_legacy {
                        let current_host = current_value
                            .as_ref()
                            .and_then(|value| serde_json::from_value::<AccessFile>(value.clone()).ok())
                            .and_then(|file| file.host);
                        if let Err(error) = write_access_file(&list.path, current_host.as_deref()) {
                            tracing::warn!("access list: could not migrate {}: {error}", list.path.display());
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        "access list: could not lock {} for migration: {error}",
                        path.display()
                    );
                }
            }
        }
        list
    }

    /// The Host's `open_id`, when claimed.
    pub fn host(&self) -> Option<&str> {
        self.host.as_deref()
    }

    /// Whether the bot has been claimed.
    pub fn is_claimed(&self) -> bool {
        self.host.is_some()
    }

    /// The declared version this build refused to interpret, if any. Callers
    /// that could write the file must treat this as sticky.
    pub(crate) fn unsupported_version(&self) -> Option<&str> {
        self.unsupported.as_deref()
    }

    /// Claim the bot for `open_id` and persist. One-time: returns `false` and
    /// changes nothing when a Host is already recorded. The record is written
    /// before the in-memory state flips, so a failed write leaves the list
    /// unclaimed rather than in-memory-claimed with nothing on disk.
    pub fn claim(&mut self, open_id: &str) -> crate::error::Result<bool> {
        let _lock = AccessLock::acquire(&self.path)?;
        self.claim_locked(open_id)
    }

    fn claim_locked(&mut self, open_id: &str) -> crate::error::Result<bool> {
        self.ensure_supported("a claim")?;
        let fresh = Self::load_read_only(&self.path);
        if let Some(declared) = fresh.unsupported_version() {
            return Err(crate::error::BridgeError::State(format!(
                "{} declares unsupported format version {declared}; refusing to overwrite it with a claim",
                self.path.display()
            )));
        }
        if let Some(host) = fresh.host() {
            self.host = Some(host.to_string());
            return Ok(false);
        }
        if self.host.is_some() {
            return Ok(false);
        }
        self.persist(Some(open_id), "a claim")?;
        self.host = Some(open_id.to_string());
        Ok(true)
    }

    /// Return the list to unclaimed and persist it atomically (ADR-0132).
    /// Returns whether a Host was cleared. An unsupported declared version is
    /// refused untouched, and the write precedes clearing memory so a failed
    /// persist leaves the claimed state intact. The caller must hold the
    /// Access List's update lock across this write.
    pub(crate) fn reset_locked(&mut self) -> crate::error::Result<bool> {
        self.ensure_supported("a reset")?;
        let fresh = Self::load_read_only(&self.path);
        if let Some(declared) = fresh.unsupported_version() {
            return Err(crate::error::BridgeError::State(format!(
                "{} declares unsupported format version {declared}; refusing to overwrite it with a reset",
                self.path.display()
            )));
        }
        if self.host.is_none() && fresh.host().is_none() {
            return Ok(false);
        }
        self.persist(None, "a reset")?;
        self.host = None;
        Ok(true)
    }

    fn ensure_supported(&self, action: &str) -> crate::error::Result<()> {
        if let Some(declared) = self.unsupported.as_deref() {
            return Err(crate::error::BridgeError::State(format!(
                "{} declares unsupported format version {declared}; refusing to overwrite it with {action}",
                self.path.display()
            )));
        }
        Ok(())
    }

    fn persist(&self, host: Option<&str>, action: &str) -> crate::error::Result<()> {
        let fresh = Self::load_read_only(&self.path);
        if let Some(declared) = fresh.unsupported_version() {
            return Err(crate::error::BridgeError::State(format!(
                "{} declares unsupported format version {declared}; refusing to overwrite it with {action}",
                self.path.display()
            )));
        }
        write_access_file(&self.path, host)?;
        Ok(())
    }
}

/// An exclusive OS file lock for one Access List, shared by Claim and Reset
/// across processes. The lock file is a persistent sibling; the OS releases
/// the lock when the process exits.
pub(crate) struct AccessLock {
    _file: std::fs::File,
}

impl AccessLock {
    pub(crate) fn acquire(path: &Path) -> crate::error::Result<Self> {
        let lock_path = access_lock_path(path);
        if let Some(parent) = lock_path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|error| {
                crate::error::BridgeError::State(format!("无法锁定访问名单 {}：{error}", path.display()))
            })?;
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|error| {
                crate::error::BridgeError::State(format!("无法锁定访问名单 {}：{error}", path.display()))
            })?;
        file.lock().map_err(|error| {
            crate::error::BridgeError::State(format!("无法锁定访问名单 {}：{error}", path.display()))
        })?;
        Ok(Self { _file: file })
    }
}

fn access_lock_path(path: &Path) -> PathBuf {
    let mut lock = path.as_os_str().to_os_string();
    lock.push(".lock");
    PathBuf::from(lock)
}

/// Write the current on-disk shape (ADR-0091), atomically enough for a
/// best-effort store.
fn write_access_file(path: &Path, host: Option<&str>) -> std::io::Result<()> {
    let data = serde_json::to_string_pretty(&AccessFile {
        version: crate::state::STATE_FORMAT_VERSION,
        host: host.map(str::to_string),
    })?;
    // Atomic (temp file + rename): a crash must never truncate the Host entry
    // to an unclaimed file (ADR-0091).
    crate::bridge::sidecar::write_atomic(path, data.as_bytes())
}

/// The runtime gate state: the Access List plus the startup Claim Code.
#[derive(Debug)]
pub struct Access {
    list: AccessList,
    /// Present only while unclaimed: printed at startup, rotated every start,
    /// never persisted, consumed by the first successful Claim.
    claim_code: Option<String>,
}

/// What the gate decides for one inbound action.
#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    /// The Principal is the Host.
    Allow,
    /// A matching Claim from a p2p chat: record the sender as Host.
    Claim,
    /// A Claim attempt on an already-claimed bot: acknowledge, change nothing.
    AlreadyClaimed,
    /// Refuse — nothing reaches the backend.
    Deny(DenyReason),
}

#[derive(Debug, PartialEq, Eq)]
pub enum DenyReason {
    /// No Host recorded yet — only the Claim is served.
    Unclaimed,
    /// Claimed, but the action's Principal is not the Host (or is missing).
    NotHost,
}

impl Access {
    /// Load the list from `path` and mint a Claim Code when it is unclaimed.
    /// The code is logged once here — the startup log is the only place it is
    /// ever shown.
    pub fn new(path: PathBuf) -> Self {
        let list = AccessList::load(&path);
        if let Some(declared) = list.unsupported_version() {
            tracing::error!(
                "refusing to offer a claim code: {} declares unsupported format version {declared}",
                path.display()
            );
        }
        let claim_code =
            (!list.is_claimed() && list.unsupported_version().is_none()).then(generate_claim_code);
        let access = Self { list, claim_code };
        if let Some(code) = access.claim_code() {
            tracing::warn!("cola 尚未认领 —— 认领码: {code}（在飞书私聊中发送 /claim {code} 成为机主）");
        }
        access
    }

    /// The startup Claim Code, while unclaimed.
    pub fn claim_code(&self) -> Option<&str> {
        self.claim_code.as_deref()
    }

    /// Authorize one inbound action — its Principal: the message's sender or
    /// the card click's user. `is_p2p` restricts the Claim to a private chat.
    pub fn decide(&self, principal: Option<&str>, is_p2p: bool, text: &str) -> Decision {
        // Re-read the Access List so a Host written out-of-process (for
        // example by `cola setup`) is honored immediately: a stale unclaimed
        // snapshot must neither accept its old Claim Code nor deny that Host.
        let fresh = AccessList::load_read_only(&self.list.path);
        if fresh.unsupported_version().is_some() {
            return Decision::Deny(DenyReason::Unclaimed);
        }
        if let Some(code) = claim_code_of(text) {
            if fresh.is_claimed() {
                return Decision::AlreadyClaimed;
            }
            return if is_p2p && principal.is_some() && self.claim_code.as_deref() == Some(code) {
                Decision::Claim
            } else {
                Decision::Deny(DenyReason::Unclaimed)
            };
        }
        if !fresh.is_claimed() {
            return Decision::Deny(DenyReason::Unclaimed);
        }
        if principal == fresh.host() {
            Decision::Allow
        } else {
            Decision::Deny(DenyReason::NotHost)
        }
    }

    /// Record `open_id` as the Host after a [`Decision::Claim`]. One-time:
    /// `false` means the list already had a Host.
    pub fn claim(&mut self, open_id: &str) -> crate::error::Result<bool> {
        let claimed = self.list.claim(open_id)?;
        if claimed || self.list.is_claimed() {
            self.claim_code = None;
        }
        Ok(claimed)
    }
}

/// The code a `/claim <code>` message carries, or `None` when the text is not
/// a claim attempt. Every `/claim ...` message is a claim attempt — it must
/// never fall through to the model as a forwarded prompt — and only the first
/// argument is read; a bare `/claim` carries an empty code (never matches).
fn claim_code_of(text: &str) -> Option<&str> {
    let mut parts = text.split_whitespace();
    match parts.next() {
        Some("/claim") => Some(parts.next().unwrap_or("")),
        _ => None,
    }
}

/// 8 characters, ambiguous glyphs excluded (no 0/O, 1/I), derived from a v4
/// UUID's bytes. Short enough to transcribe from a log, long enough that
/// guessing it over a chat is impractical.
fn generate_claim_code() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    uuid::Uuid::new_v4()
        .as_bytes()
        .iter()
        .take(8)
        .map(|byte| ALPHABET[*byte as usize % ALPHABET.len()] as char)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reset_list(list: &mut AccessList) -> crate::error::Result<bool> {
        let _lock = AccessLock::acquire(&list.path)?;
        list.reset_locked()
    }

    #[test]
    fn absent_file_is_unclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let list = AccessList::load(&dir.path().join("access.json"));
        assert!(!list.is_claimed());
        assert_eq!(list.host(), None);
    }

    #[test]
    fn claim_persists_the_host() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("access.json");
        let mut list = AccessList::load(&path);
        assert!(list.claim("ou_alice").unwrap());
        assert_eq!(list.host(), Some("ou_alice"));
        assert_eq!(AccessList::load(&path).host(), Some("ou_alice"));
    }

    #[test]
    fn claim_is_one_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("access.json");
        let mut list = AccessList::load(&path);
        assert!(list.claim("ou_alice").unwrap());
        assert!(!list.claim("ou_bob").unwrap());
        assert_eq!(AccessList::load(&path).host(), Some("ou_alice"));
    }

    #[test]
    fn malformed_file_is_unclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("access.json");
        std::fs::write(&path, "not json").unwrap();
        let list = AccessList::load(&path);
        assert!(!list.is_claimed());
        assert_eq!(list.host(), None);
    }

    #[test]
    fn failed_persist_leaves_the_list_unclaimed() {
        let dir = tempfile::tempdir().unwrap();
        // The parent path is a file, so creating the parent directory fails.
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, "x").unwrap();
        let mut list = AccessList::load(&blocker.join("access.json"));
        assert!(list.claim("ou_alice").is_err());
        assert!(!list.is_claimed(), "a failed write must not claim in memory");
    }

    #[test]
    fn unclaimed_access_mints_a_code_without_writing_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("access.json");
        let mut access = Access::new(path.clone());
        assert!(access.claim_code().is_some(), "unclaimed has a code");
        assert!(!path.exists(), "the claim code must never be persisted");
        assert!(access.claim("ou_alice").unwrap());
        assert_eq!(access.claim_code(), None, "claiming retires the code");
        assert_eq!(AccessList::load(&path).host(), Some("ou_alice"));
    }

    #[test]
    fn claim_code_is_eight_unambiguous_characters() {
        const ALPHABET: &str = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
        let code = generate_claim_code();
        assert_eq!(code.len(), 8);
        assert!(
            code.chars().all(|c| ALPHABET.contains(c)),
            "ambiguous glyph in {code}"
        );
    }

    #[test]
    fn claim_attempts_are_recognized() {
        assert_eq!(claim_code_of(" /claim abc "), Some("abc"));
        assert_eq!(claim_code_of("/claim"), Some(""));
        assert_eq!(claim_code_of("/claimx abc"), None);
        assert_eq!(claim_code_of("hello"), None);
    }

    #[test]
    fn reset_from_claimed_clears_the_host_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("access.json");
        let mut list = AccessList::load(&path);
        assert!(list.claim("ou_alice").unwrap());

        assert!(reset_list(&mut list).unwrap(), "a claimed list reports the clear");
        assert_eq!(list.host(), None);
        assert!(!list.is_claimed());
        let reloaded = AccessList::load(&path);
        assert_eq!(reloaded.host(), None, "the old Host must not survive a reload");
        assert!(
            !std::fs::read_to_string(&path).unwrap().contains("ou_alice"),
            "the on-disk record must carry no stale Host entry"
        );
    }

    #[test]
    fn reset_from_unclaimed_is_a_no_op() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("access.json");
        let mut list = AccessList::load(&path);
        assert!(!reset_list(&mut list).unwrap());
        assert!(!path.exists(), "an absent unclaimed file stays absent");
    }

    #[test]
    fn failed_reset_persist_preserves_the_claimed_state() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("state");
        let path = dir.join("access.json");
        let mut list = AccessList::load(&path);
        assert!(list.claim("ou_alice").unwrap());
        let before = std::fs::read_to_string(&path).unwrap();

        // Make creating the sibling temp file fail: move the directory aside
        // and leave a regular file where the parent directory was.
        let moved = root.path().join("moved");
        std::fs::rename(&dir, &moved).unwrap();
        std::fs::write(&dir, "not a directory").unwrap();

        assert!(reset_list(&mut list).is_err(), "the persist must fail");
        assert_eq!(
            list.host(),
            Some("ou_alice"),
            "a failed write must leave the in-memory Host unchanged"
        );
        assert_eq!(
            std::fs::read_to_string(moved.join("access.json")).unwrap(),
            before,
            "the on-disk record must be unchanged"
        );
    }

    #[test]
    fn after_reset_the_old_host_is_denied() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("access.json");
        let mut list = AccessList::load(&path);
        assert!(list.claim("ou_alice").unwrap());
        assert!(reset_list(&mut list).unwrap());

        let mut access = Access::new(path);
        assert_eq!(
            access.decide(Some("ou_alice"), true, "hi"),
            Decision::Deny(DenyReason::Unclaimed),
            "the old Host must be denied by the new unclaimed instance"
        );
        let code = access.claim_code().expect("reset mints a fresh code").to_string();
        assert_eq!(
            access.decide(Some("ou_bob"), true, &format!("/claim {code}")),
            Decision::Claim
        );
        assert!(access.claim("ou_bob").unwrap());
        assert_eq!(
            access.decide(Some("ou_alice"), true, "hi"),
            Decision::Deny(DenyReason::NotHost),
            "the old Host stays denied after the replacement claims"
        );
    }

    #[test]
    fn after_reset_a_new_principal_can_claim_and_is_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("access.json");
        let mut list = AccessList::load(&path);
        assert!(list.claim("ou_alice").unwrap());
        assert!(reset_list(&mut list).unwrap());

        let mut access = Access::new(path);
        let code = access.claim_code().unwrap().to_string();
        assert_eq!(
            access.decide(Some("ou_bob"), false, &format!("/claim {code}")),
            Decision::Deny(DenyReason::Unclaimed),
            "a group chat still cannot claim"
        );
        assert_eq!(
            access.decide(Some("ou_bob"), true, &format!("/claim {code}")),
            Decision::Claim
        );
        assert!(access.claim("ou_bob").unwrap());
        assert_eq!(access.claim_code(), None, "a successful Claim retires the code");
        assert_eq!(access.decide(Some("ou_bob"), true, "hi"), Decision::Allow);
        assert_eq!(
            AccessList::load(&dir.path().join("access.json")).host(),
            Some("ou_bob")
        );
    }

    /// ADR-0091: an unsupported declared version is sticky. The process offers
    /// no claim code, a claim refuses, and the file's bytes are never replaced.
    #[test]
    fn an_unsupported_version_is_never_overwritten_by_a_claim() {
        for raw in [
            r#"{"version":3,"host":null}"#,
            r#"{"version":2,"version":1,"host":null}"#,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("access.json");
            std::fs::write(&path, raw).unwrap();

            let mut access = Access::new(path.clone());
            assert!(access.claim_code().is_none(), "no claim code for {raw}");
            let error = access
                .claim("ou_alice")
                .expect_err("a claim must refuse the unsupported file");
            assert!(
                error.to_string().contains("unsupported"),
                "the refusal names the reason: {error}"
            );
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                raw,
                "the refused file is untouched"
            );
        }
    }

    #[test]
    fn reset_refuses_an_unsupported_version_written_after_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("access.json");
        let mut list = AccessList::load(&path);
        assert!(list.claim("ou_alice").unwrap());
        let raw = r#"{"version":3,"host":"ou_alice"}"#;
        std::fs::write(&path, raw).unwrap();

        let error = reset_list(&mut list).expect_err("a reset must refuse the newer format");
        assert!(error.to_string().contains("unsupported"), "{error}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            raw,
            "the unsupported file must stay byte-for-byte untouched"
        );
    }

    #[test]
    fn reset_clears_a_host_claimed_after_the_list_was_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("access.json");
        let mut stale = AccessList::load(&path);
        assert!(stale.host().is_none());
        let mut daemon = AccessList::load(&path);
        assert!(daemon.claim("ou_alice").unwrap());

        assert!(
            reset_list(&mut stale).unwrap(),
            "reset must clear a Host claimed after it loaded the unclaimed list"
        );
        assert_eq!(
            AccessList::load(&path).host(),
            None,
            "the concurrently claimed Host must not survive the reset"
        );
    }

    #[test]
    fn reset_refuses_an_unsupported_version_untouched() {
        for raw in [
            r#"{"version":3,"host":"ou_alice"}"#,
            r#"{"version":2,"version":1,"host":"ou_alice"}"#,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("access.json");
            std::fs::write(&path, raw).unwrap();

            let mut list = AccessList::load(&path);
            let error = reset_list(&mut list).expect_err("a reset must refuse the unsupported file");
            assert!(
                error.to_string().contains("unsupported"),
                "the refusal names the reason: {error}"
            );
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                raw,
                "the refused file is untouched"
            );
        }
    }
}
