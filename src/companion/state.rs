//! Companion mode persistence, supervisor lock, and retry backoff.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::state::{STATE_FORMAT_VERSION, StateLayout};

/// How ChatGPT Desktop attaches to Codex. `shared` points Desktop at the
/// app-server daemon through the loopback bridge; `standalone` removes that
/// redirect so Desktop falls back to its embedded server while cola keeps its
/// daemon.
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

/// Read the persisted mode. A missing or unreadable file defaults to `shared`,
/// which makes a fresh Windows install attach Desktop to the shared daemon.
pub(crate) fn load_mode(layout: &StateLayout) -> Mode {
    std::fs::read_to_string(layout.companion_state())
        .ok()
        .and_then(|raw| serde_json::from_str::<CompanionFile>(&raw).ok())
        .and_then(|file| file.mode)
        .unwrap_or_default()
}

/// Persist the mode and return the previous one. The write is a temp-file
/// rename in the same directory so a crash never leaves a truncated file.
pub(crate) fn save_mode(layout: &StateLayout, mode: Mode) -> anyhow::Result<Mode> {
    let path = layout.companion_state();
    let previous = load_mode(layout);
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
    /// reclaimed.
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
                    use std::io::Write;
                    writeln!(file, "{}", std::process::id())?;
                    return Ok(Some(Self { path }));
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => match lock_owner(&path) {
                    Some(pid) if is_live_owner(pid) => return Ok(None),
                    None => {
                        let fresh_empty = std::fs::metadata(&path).is_ok_and(|meta| {
                            meta.len() == 0
                                && meta
                                    .modified()
                                    .ok()
                                    .and_then(|time| time.elapsed().ok())
                                    .is_some_and(|age| age < Duration::from_secs(5))
                        });
                        if fresh_empty {
                            std::thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        anyhow::bail!(
                            "companion supervisor lock {} is malformed; confirm no supervisor is running and delete it",
                            path.display()
                        );
                    }
                    Some(_) => {
                        let _guard = match ReclaimGuard::try_acquire(guard_path.clone()) {
                            Some(guard) => guard,
                            None => {
                                std::thread::sleep(Duration::from_millis(10));
                                continue;
                            }
                        };
                        if lock_owner(&path).is_some_and(|pid| !is_live_owner(pid)) {
                            let _ = std::fs::remove_file(&path);
                        }
                        match std::fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(&path)
                        {
                            Ok(mut file) => {
                                use std::io::Write;
                                writeln!(file, "{}", std::process::id())?;
                                return Ok(Some(Self { path }));
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                            Err(error) => return Err(error.into()),
                        }
                    }
                },
                Err(error) => return Err(error.into()),
            }
        }
    }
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
                    use std::io::Write;
                    let _ = writeln!(file, "{}", std::process::id());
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
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| raw.trim().parse::<i32>().ok())
        .filter(|pid| *pid > 0)
}

/// The live supervisor PID, if one holds the lock.
pub(crate) fn supervisor_pid(layout: &StateLayout) -> Option<i32> {
    lock_owner(&layout.companion_lock())
        .filter(|pid| crate::process::alive(*pid) && is_supervisor_process(*pid))
}

/// Whether `pid` looks like `cola companion run` (or the hidden launcher that
/// re-execs it), so a reused PID is never treated as the supervisor.
fn is_supervisor_process(pid: i32) -> bool {
    let cmd = crate::process::cmd(pid).unwrap_or_default();
    if cmd.iter().any(|arg| arg == "companion") && cmd.iter().any(|arg| arg == "run") {
        return true;
    }
    crate::process::exe(pid).is_some_and(|exe| {
        let name = exe
            .file_name()
            .map(|name| name.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        name.contains("cola-companion")
    })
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
        assert_eq!(load_mode(&layout), Mode::Shared);

        assert_eq!(save_mode(&layout, Mode::Standalone).unwrap(), Mode::Shared);
        assert_eq!(load_mode(&layout), Mode::Standalone);
        assert_eq!(save_mode(&layout, Mode::Shared).unwrap(), Mode::Standalone);
        assert_eq!(load_mode(&layout), Mode::Shared);
    }

    #[test]
    fn malformed_mode_file_falls_back_to_shared() {
        let home = tempfile::tempdir().unwrap();
        let layout = StateLayout::for_home(home.path());
        std::fs::create_dir_all(home.path().join(".cola")).unwrap();
        std::fs::write(layout.companion_state(), b"{").unwrap();
        assert_eq!(load_mode(&layout), Mode::Shared);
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
        assert!(!path.exists());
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
        assert!(!dir.path().join("companion.lock.reclaim").exists());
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
