//! Companion mode persistence, supervisor lock, and retry backoff.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::state::{STATE_FORMAT_VERSION, StateLayout};

/// How ChatGPT Desktop attaches to Codex. `shared` points Desktop at the
/// app-server daemon (the Windows loopback bridge or macOS direct local-daemon
/// env); `standalone` removes that redirect so Desktop falls back to its
/// embedded server while cola keeps its daemon.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    #[default]
    Shared,
    Standalone,
}

impl Mode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Standalone => "standalone",
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct CompanionFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    mode: Option<Mode>,
}

/// Read the persisted mode. A missing or malformed file defaults to `shared`;
/// a file written by a newer state format is refused before its contents are
/// interpreted (ADR-0091).
pub(crate) fn load_mode(layout: &StateLayout) -> anyhow::Result<Mode> {
    let path = layout.companion_state();
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Mode::default()),
        Err(error) => return Err(error.into()),
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Ok(Mode::default());
    };
    let version = match value.get("version") {
        None => 0,
        Some(version) => version.as_u64().ok_or_else(|| {
            anyhow::anyhow!("{} 的 version 字段不是非负整数，拒绝读取或覆盖", path.display())
        })?,
    };
    if version > u64::from(STATE_FORMAT_VERSION) {
        anyhow::bail!(
            "{} 的格式版本 {} 高于当前支持的版本 {}，拒绝读取或覆盖",
            path.display(),
            version,
            STATE_FORMAT_VERSION
        );
    }
    let mode = match value.get("mode").and_then(|mode| mode.as_str()) {
        Some("standalone") => Mode::Standalone,
        Some("shared") => Mode::Shared,
        _ => Mode::default(),
    };
    Ok(mode)
}

/// Persist the mode and return the previous one. The write is a temp-file
/// rename in the same directory so a crash never leaves a truncated file.
/// A newer on-disk version is refused before any write (ADR-0091).
pub(crate) fn save_mode(layout: &StateLayout, mode: Mode) -> anyhow::Result<Mode> {
    let path = layout.companion_state();
    let previous = load_mode(layout)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = CompanionFile {
        version: STATE_FORMAT_VERSION,
        mode: Some(mode),
    };
    let data = serde_json::to_vec_pretty(&file)?;
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, data)?;
    if let Err(error) = std::fs::rename(&temp, &path) {
        let _ = std::fs::remove_file(&temp);
        return Err(error.into());
    }
    Ok(previous)
}

/// Hold the companion supervisor singleton lock for the process lifetime.
pub(crate) struct SupervisorLock {
    path: PathBuf,
}

impl SupervisorLock {
    /// Take the lock, or `Ok(None)` when a live supervisor already owns it.
    /// A file naming a dead PID — or a live PID reused by another program — is
    /// reclaimed. Empty locks are retried while fresh (another starter is
    /// writing its PID) and reclaimed once old enough to be a crash leftover.
    pub(crate) fn acquire(path: PathBuf) -> anyhow::Result<Option<Self>> {
        Self::acquire_with(path, |pid| {
            crate::process::alive(pid) && is_supervisor_process(pid)
        })
    }

    fn acquire_with(path: PathBuf, is_live_owner: impl Fn(i32) -> bool) -> anyhow::Result<Option<Self>> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let guard_path = path.with_file_name(format!(
            "{}.reclaim",
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "companion.lock".to_string())
        ));
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    write_pid(&mut file)?;
                    return Ok(Some(Self { path }));
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if let Some(pid) = lock_owner(&path)
                        && is_live_owner(pid)
                    {
                        return Ok(None);
                    }
                    if lock_owner(&path).is_none() && !empty_lock_is_stale(&path) {
                        if lock_file_is_fresh(&path) {
                            std::thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        anyhow::bail!(
                            "companion supervisor lock {} is malformed; confirm no supervisor is running and delete it",
                            path.display()
                        );
                    }
                    let Some(_guard) = ReclaimGuard::try_acquire(guard_path.clone()) else {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    };
                    let owner = lock_owner(&path);
                    let stale = match owner {
                        Some(pid) => !is_live_owner(pid),
                        None => {
                            std::fs::metadata(&path).is_ok_and(|meta| meta.len() == 0)
                                && empty_lock_is_stale(&path)
                        }
                    };
                    if !stale {
                        if owner.is_some_and(&is_live_owner) {
                            return Ok(None);
                        }
                        continue;
                    }
                    let _ = std::fs::remove_file(&path);
                    match std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&path)
                    {
                        Ok(mut file) => {
                            write_pid(&mut file)?;
                            return Ok(Some(Self { path }));
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(error) => return Err(error.into()),
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
}

fn lock_file_is_fresh(path: &Path) -> bool {
    std::fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.elapsed().ok())
        .is_some_and(|age| age < Duration::from_secs(5))
}

fn write_pid(file: &mut std::fs::File) -> std::io::Result<()> {
    use std::io::Write;
    file.write_all(format!("{}\n", std::process::id()).as_bytes())
}

fn empty_lock_is_stale(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return true;
    };
    if meta.len() != 0 {
        return false;
    }
    meta.modified()
        .ok()
        .and_then(|time| time.elapsed().ok())
        .is_some_and(|age| age >= Duration::from_secs(5))
}

struct ReclaimGuard(PathBuf);

impl ReclaimGuard {
    fn try_acquire(path: PathBuf) -> Option<Self> {
        for _ in 0..2 {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    let _ = write_pid(&mut file);
                    return Some(Self(path));
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let stale = match lock_owner(&path) {
                        Some(pid) => !crate::process::alive(pid),
                        None => std::fs::metadata(&path)
                            .and_then(|meta| meta.modified())
                            .ok()
                            .and_then(|modified| modified.elapsed().ok())
                            .is_some_and(|age| age > Duration::from_secs(5)),
                    };
                    if stale {
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                    return None;
                }
                Err(_) => return None,
            }
        }
        None
    }
}

impl Drop for ReclaimGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Drop for SupervisorLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The PID named by a companion lock or pid file, when parseable.
pub(crate) fn lock_owner(path: &Path) -> Option<i32> {
    let raw = std::fs::read_to_string(path).ok()?;
    if !raw.ends_with('\n') {
        return None;
    }
    raw.lines()
        .next()
        .and_then(|line| line.trim().parse::<i32>().ok())
        .filter(|pid| *pid > 0)
}

/// Write a companion-owned pid file (bridge or spawned cola).
pub(crate) fn write_pid_file(path: &Path, pid: i32) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, format!("{pid}\n"))?;
    Ok(())
}

/// The live supervisor PID, if one holds the lock.
pub(crate) fn supervisor_pid(layout: &StateLayout) -> Option<i32> {
    lock_owner(&layout.companion_lock())
        .filter(|pid| crate::process::alive(*pid) && is_supervisor_process(*pid))
}

/// Whether `pid` looks like `cola companion run` (or the hidden launcher that
/// re-execs it), so a reused PID is never treated as the supervisor.
fn is_supervisor_process(pid: i32) -> bool {
    if !super::platform::is_cola_binary(pid) {
        return false;
    }
    let cmd = crate::process::cmd(pid).unwrap_or_default();
    cmd.iter().any(|arg| arg == "companion") && cmd.iter().any(|arg| arg == "run")
}

/// Exponential retry delay: `base`, `2*base`, ... capped at `max`.
pub(crate) fn backoff_delay(failures: u32, base: Duration, max: Duration) -> Duration {
    let exponent = failures.saturating_sub(1).min(6);
    base.saturating_mul(1u32 << exponent).min(max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_round_trips_and_defaults_to_shared() {
        let home = tempfile::tempdir().unwrap();
        let layout = StateLayout::for_home(home.path());
        assert_eq!(load_mode(&layout).unwrap(), Mode::Shared);

        assert_eq!(save_mode(&layout, Mode::Standalone).unwrap(), Mode::Shared);
        assert_eq!(load_mode(&layout).unwrap(), Mode::Standalone);
        assert_eq!(save_mode(&layout, Mode::Shared).unwrap(), Mode::Standalone);
        assert_eq!(load_mode(&layout).unwrap(), Mode::Shared);
    }

    #[test]
    fn a_newer_mode_file_version_is_refused_and_never_overwritten() {
        let home = tempfile::tempdir().unwrap();
        let layout = StateLayout::for_home(home.path());
        std::fs::create_dir_all(home.path().join(".cola")).unwrap();
        let original = r#"{"version":99,"mode":"future-mode","future_field":true}"#;
        std::fs::write(layout.companion_state(), original).unwrap();

        assert!(load_mode(&layout).is_err());
        assert!(save_mode(&layout, Mode::Shared).is_err());
        assert_eq!(
            std::fs::read_to_string(layout.companion_state()).unwrap(),
            original
        );
    }

    #[test]
    fn malformed_mode_file_falls_back_to_shared() {
        let home = tempfile::tempdir().unwrap();
        let layout = StateLayout::for_home(home.path());
        std::fs::create_dir_all(home.path().join(".cola")).unwrap();
        std::fs::write(layout.companion_state(), b"{").unwrap();
        assert_eq!(load_mode(&layout).unwrap(), Mode::Shared);
    }

    #[test]
    fn supervisor_lock_refuses_a_live_owner_and_reclaims_a_dead_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("companion.lock");

        let own = std::process::id() as i32;
        let lock = SupervisorLock::acquire_with(path.clone(), |pid| pid == own)
            .unwrap()
            .expect("first acquire");
        assert!(
            SupervisorLock::acquire_with(path.clone(), |pid| pid == own)
                .unwrap()
                .is_none()
        );
        drop(lock);

        std::fs::write(&path, format!("{}\n", i32::MAX - 1)).unwrap();
        let reclaimed = SupervisorLock::acquire_with(path.clone(), |pid| pid == own)
            .unwrap()
            .expect("stale lock reclaimed");
        assert_eq!(lock_owner(&path), Some(std::process::id() as i32));
        drop(reclaimed);
        assert!(!path.exists(), "dropping the lock removes companion.lock");
    }

    #[test]
    fn concurrent_stale_reclaim_yields_exactly_one_supervisor() {
        use std::sync::{Arc, Barrier};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("companion.lock");
        std::fs::write(&path, format!("{}\n", i32::MAX - 1)).unwrap();
        let own = std::process::id() as i32;
        let barrier = Arc::new(Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let path = path.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    SupervisorLock::acquire_with(path, |pid| pid == own).unwrap()
                })
            })
            .collect();
        let locks: Vec<_> = handles.into_iter().map(|handle| handle.join().unwrap()).collect();
        assert_eq!(locks.iter().filter(|lock| lock.is_some()).count(), 1);
        drop(locks);
        assert!(
            !dir.path().join("companion.lock.reclaim").exists(),
            "the reclaim guard is cleaned up"
        );
    }

    #[test]
    fn a_dead_reclaim_guard_does_not_block_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("companion.lock");
        std::fs::write(&path, format!("{}\n", i32::MAX - 1)).unwrap();
        std::fs::write(
            dir.path().join("companion.lock.reclaim"),
            format!("{}\n", i32::MAX - 1),
        )
        .unwrap();
        let own = std::process::id() as i32;
        let lock = SupervisorLock::acquire_with(path, |pid| pid == own)
            .unwrap()
            .expect("stale guard reclaimed");
        assert_eq!(lock_owner(&dir.path().join("companion.lock")), Some(own));
        drop(lock);
    }

    #[test]
    fn an_old_empty_lock_file_is_reclaimed_after_partial_creation() {
        use std::fs::File;
        use std::time::SystemTime;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("companion.lock");
        std::fs::write(&path, b"").unwrap();
        let file = File::options().write(true).open(&path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(10))
            .unwrap();
        drop(file);

        let own = std::process::id() as i32;
        let lock = SupervisorLock::acquire_with(path, |pid| pid == own)
            .unwrap()
            .expect("old empty lock reclaimed");
        assert_eq!(lock_owner(&dir.path().join("companion.lock")), Some(own));
        drop(lock);
    }

    #[test]
    fn backoff_doubles_then_caps() {
        let base = Duration::from_secs(5);
        let max = Duration::from_secs(60);
        assert_eq!(backoff_delay(1, base, max), Duration::from_secs(5));
        assert_eq!(backoff_delay(2, base, max), Duration::from_secs(10));
        assert_eq!(backoff_delay(3, base, max), Duration::from_secs(20));
        assert_eq!(backoff_delay(4, base, max), Duration::from_secs(40));
        assert_eq!(backoff_delay(5, base, max), Duration::from_secs(60));
        assert_eq!(backoff_delay(60, base, max), Duration::from_secs(60));
        assert_eq!(backoff_delay(0, base, max), Duration::from_secs(5));
    }
}
