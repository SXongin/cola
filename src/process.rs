//! Process-table reads shared by the daemon's own lifecycle (the singleton
//! lock, `/restart`, autostart detection) and by the OpenCode adapter's server
//! lifecycle.
//!
//! These are deliberately client-neutral: nothing here knows what an
//! `opencode serve` is. The adapter's discovery predicates live with the
//! adapter's discovery module; sysinfo is the one implementation
//! on every platform (there is no `/proc` on macOS/Windows).

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

/// Every visible process id, from sysinfo. Used to locate a daemon when its
/// HOME differs from the CLI's so the CLI cannot know its singleton-lock path.
pub fn pids() -> Vec<i32> {
    let Ok(mut system) = System::new() else {
        return Vec::new();
    };
    system.refresh_processes(ProcessesToUpdate::All, true);
    system.processes().keys().map(|pid| pid.as_u32() as i32).collect()
}

/// The command-line args of a process, from sysinfo (None if not visible).
pub fn cmd(pid: i32) -> Option<Vec<String>> {
    let mut system = System::new().ok()?;
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[Pid::from_u32(pid as u32)]),
        false,
        ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always),
    );
    system
        .process(Pid::from_u32(pid as u32))
        .map(|p| p.cmd().iter().map(|s| s.to_string_lossy().into_owned()).collect())
}

/// The executable a process is running, from sysinfo (None if not visible or
/// the platform does not report it). `cola restart` uses it to re-exec the lock
/// holder by its own absolute binary path rather than a possibly-relative
/// argv[0] (ADR-0081).
pub fn exe(pid: i32) -> Option<std::path::PathBuf> {
    let mut system = System::new().ok()?;
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[Pid::from_u32(pid as u32)]),
        false,
        ProcessRefreshKind::nothing().with_exe(UpdateKind::Always),
    );
    system
        .process(Pid::from_u32(pid as u32))
        .and_then(|p| p.exe().map(|e| e.to_path_buf()))
}

/// The executable file name cola runs under (`cola`, `cola-<suffix>`, and the
/// Windows `.exe` forms). A directory named `cola` in the path is not identity.
pub(crate) fn is_cola_executable_name(path: &std::path::Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let name = name.to_ascii_lowercase();
    name == "cola" || name == "cola.exe" || name.starts_with("cola-")
}

/// The environment of a process, from sysinfo (`None` if not visible). Used to
/// tell whether a supervisor owns a running cola (ADR-0021): systemd stamps
/// `INVOCATION_ID`/`SYSTEMD_EXEC_PID` into every unit process, launchd sets
/// `XPC_SERVICE_NAME`. Reading another process's env is best-effort — it is
/// limited to same-user processes on macOS/Windows.
pub fn environ(pid: i32) -> Option<Vec<String>> {
    let mut system = System::new().ok()?;
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[Pid::from_u32(pid as u32)]),
        false,
        ProcessRefreshKind::nothing().with_environ(UpdateKind::Always),
    );
    system.process(Pid::from_u32(pid as u32)).map(|p| {
        p.environ()
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect()
    })
}

/// Whether the process `pid` runs as the same user as this process. Used by
/// the loopback bridge to refuse another local account's connections; any
/// failure to read either side's user id returns `false`.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn same_user(pid: i32) -> bool {
    let Ok(mut system) = System::new() else {
        return false;
    };
    let own = Pid::from_u32(std::process::id());
    let other = Pid::from_u32(pid as u32);
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[own, other]),
        false,
        ProcessRefreshKind::nothing()
            .without_tasks()
            .with_user(UpdateKind::Always),
    );
    match (
        system.process(own).and_then(|process| process.user_id()),
        system.process(other).and_then(|process| process.user_id()),
    ) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

/// The working directory of a process, from sysinfo (`None` if not visible).
/// `cola restart` re-execs the replacement in the instance's own directory so a
/// relative `--config` or a `./cola.toml` resolves exactly as it did.
pub fn cwd(pid: i32) -> Option<std::path::PathBuf> {
    let mut system = System::new().ok()?;
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[Pid::from_u32(pid as u32)]),
        false,
        ProcessRefreshKind::nothing().with_cwd(UpdateKind::Always),
    );
    system
        .process(Pid::from_u32(pid as u32))
        .and_then(|p| p.cwd().map(|c| c.to_path_buf()))
}

/// Whether a PID refers to a live process (not a zombie, not missing).
///
/// Conservative on platforms where sysinfo cannot determine zombie state: a
/// process that exists but whose status is unknown is treated as alive, so a
/// lock is never stolen from a process that might still be running. The same
/// rule covers a process table that cannot be built at all: nothing can be
/// verified, so the PID counts as alive (ADR-0005, "alive-but-unverifiable =
/// alive").
pub fn alive(pid: i32) -> bool {
    alive_in(System::new(), pid)
}

/// The decision [`alive`] makes from one process-table construction. Split out
/// so the ADR-0005 fallback — a table that cannot be built counts as alive — is
/// testable: on Linux construction never actually fails.
fn alive_in(table: Result<System, sysinfo::Error>, pid: i32) -> bool {
    let Ok(mut system) = table else {
        return true;
    };
    system.refresh_processes(ProcessesToUpdate::Some(&[Pid::from_u32(pid as u32)]), false);
    match system.process(Pid::from_u32(pid as u32)) {
        Some(p) => p.status() != sysinfo::ProcessStatus::Zombie,
        None => false,
    }
}

/// Terminate a process. On unix this sends SIGTERM (graceful: the process's
/// Drop handlers run, releasing the singleton lock and the Feishu WS); the
/// caller should poll [`alive`] and escalate to SIGKILL via [`force_kill`]. On
/// Windows there is no POSIX signal and the graceful `taskkill /PID` first
/// stage is a no-op for a windowless CLI, so we go straight to `taskkill /F`.
pub fn terminate(pid: i32) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("kill").arg(pid.to_string()).status();
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let status = std::process::Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .creation_flags(crate::windows_flags::CREATE_NO_WINDOW)
            .status()?;
        if status.success() {
            Ok(())
        } else {
            anyhow::bail!("taskkill /F failed for pid {}", pid)
        }
    }
}

/// One short-lived query process, captured and bounded: `None` when the program
/// cannot be started or does not exit within `timeout` (the child is killed and
/// reaped). Supervisor state queries (`systemctl --user is-active`,
/// `launchctl print`) go through this, because a wedged user manager must read
/// as unknown rather than hang `cola status`/`doctor` (ADR-0081, issue #716).
///
/// Output is captured into a regular file, not a pipe: once the direct child
/// exits, a descendant that inherited the handle cannot keep the read open —
/// a pipe drain would wait for that descendant with no deadline at all.
pub(crate) fn output_with_deadline(
    program: &str,
    args: &[&str],
    timeout: std::time::Duration,
) -> Option<std::process::Output> {
    output_with_deadline_env(program, args, &[], timeout)
}

/// [`output_with_deadline`] with extra environment variables set on the child.
/// Values travel in the child environment, never interpolated into a script.
pub(crate) fn output_with_deadline_env(
    program: &str,
    args: &[&str],
    envs: &[(&str, &str)],
    timeout: std::time::Duration,
) -> Option<std::process::Output> {
    run_with_deadline(program, args, envs, timeout, false)
}

/// The same bounded capture, also collecting stderr into a private temp file.
/// `lsof` diagnostics must stay visible because exit 1 with stderr is a probe
/// failure, not a clean no-match.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn output_with_stderr_with_deadline(
    program: &str,
    args: &[&str],
    timeout: std::time::Duration,
) -> Option<std::process::Output> {
    run_with_deadline(program, args, &[], timeout, true)
}

fn run_with_deadline(
    program: &str,
    args: &[&str],
    envs: &[(&str, &str)],
    timeout: std::time::Duration,
    capture_stderr: bool,
) -> Option<std::process::Output> {
    use std::io::{Read, Seek, SeekFrom};
    use std::process::{Command, Output, Stdio};

    let (stdout_reader, stdout_path) = private_temp_file()?;
    let Ok(stdout_writer) = stdout_reader.try_clone() else {
        let _ = std::fs::remove_file(&stdout_path);
        return None;
    };
    let (stderr_reader, stderr_path, stderr_writer) = if capture_stderr {
        let (reader, path) = private_temp_file()?;
        let Ok(writer) = reader.try_clone() else {
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_file(&stdout_path);
            return None;
        };
        (Some(reader), Some(path), Some(writer))
    } else {
        (None, None, None)
    };
    let cleanup = || {
        let _ = std::fs::remove_file(&stdout_path);
        if let Some(path) = &stderr_path {
            let _ = std::fs::remove_file(path);
        }
    };
    let mut command = Command::new(program);
    for (key, value) in envs {
        command.env(key, value);
    }
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_writer));
    if let Some(writer) = stderr_writer {
        command.stderr(Stdio::from(writer));
    } else {
        command.stderr(Stdio::null());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(crate::windows_flags::CREATE_NO_WINDOW);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(_) => {
            cleanup();
            return None;
        }
    };
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                cleanup();
                return None;
            }
        }
    };
    let read_temp = |mut reader: std::fs::File| -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        reader
            .seek(SeekFrom::Start(0))
            .and_then(|_| reader.read_to_end(&mut bytes))
            .ok()?;
        Some(bytes)
    };
    let stdout = read_temp(stdout_reader);
    let stderr = match stderr_reader {
        Some(reader) => read_temp(reader).unwrap_or_default(),
        None => Vec::new(),
    };
    cleanup();
    Some(Output {
        status,
        stdout: stdout?,
        stderr,
    })
}

/// A fresh, owner-only temp file for one query's captured output. The captured
/// bytes can include a unit's `Environment=` secrets (`systemctl show`), so the
/// file must never be readable by another local account while it exists: created
/// `0600` on Unix, in the platform temp directory (per-user on Windows).
fn private_temp_file() -> Option<(std::fs::File, std::path::PathBuf)> {
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    let path = std::env::temp_dir().join(format!(
        "cola-query-{}-{}-{}.out",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(&path).ok().map(|file| (file, path))
}

/// Force-kill a process (SIGKILL on unix). No-op on Windows, where
/// [`terminate`] already force-terminated.
pub fn force_kill(pid: i32) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status();
        Ok(())
    }
    #[cfg(windows)]
    {
        let _ = pid;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alive_detects_own_process() {
        assert!(alive(std::process::id() as i32));
    }

    #[test]
    fn cmd_reads_own_command_line() {
        let args = cmd(std::process::id() as i32).expect("the test process is visible");
        assert!(!args.is_empty(), "a live process has a command line: {args:?}");
    }

    #[test]
    fn exe_reads_own_executable() {
        let pid = std::process::id() as i32;
        let exe = exe(pid).expect("the test process is visible");
        let expected = std::env::current_exe().expect("the test binary has a path");
        // The kernel reports the resolved spelling (`/proc/self/exe` follows the
        // symlink), so compare canonically.
        assert_eq!(
            std::fs::canonicalize(exe).ok(),
            std::fs::canonicalize(expected).ok()
        );
    }

    #[test]
    fn environ_reads_own_environment() {
        let environ = environ(std::process::id() as i32).expect("the test process is visible");
        assert!(!environ.is_empty(), "the test process's environment is not empty");
    }

    #[test]
    fn same_user_accepts_self_and_rejects_a_missing_pid() {
        assert!(same_user(std::process::id() as i32));
        assert!(!same_user(i32::MAX - 1), "a missing PID is not the same user");
    }

    #[test]
    fn cwd_reads_own_working_directory() {
        // Other tests change the process cwd concurrently, so only the fact
        // that a live process reports one is asserted here.
        let cwd = cwd(std::process::id() as i32).expect("the test process is visible");
        assert!(cwd.is_absolute(), "a cwd is absolute: {}", cwd.display());
    }

    #[test]
    fn an_unbuildable_process_table_counts_as_alive() {
        // Never steal a lock from a process the table cannot even be built to
        // look for (ADR-0005: "alive-but-unverifiable = alive").
        assert!(alive_in(Err(sysinfo::Error::Unsupported), i32::MAX - 1));
    }

    #[cfg(unix)]
    #[test]
    fn output_with_deadline_collects_a_fast_command() {
        let out = output_with_deadline("sh", &["-c", "printf active"], std::time::Duration::from_secs(5))
            .expect("a fast command answers");
        assert!(out.status.success());
        assert_eq!(out.stdout, b"active");
    }

    #[cfg(unix)]
    #[test]
    fn output_with_deadline_env_passes_values_outside_the_command_text() {
        let out = output_with_deadline_env(
            "sh",
            &["-c", "printf '%s|%s' \"$COLA_TEST_NAME\" \"$COLA_TEST_VALUE\""],
            &[("COLA_TEST_NAME", "name"), ("COLA_TEST_VALUE", "a b 'safe'")],
            std::time::Duration::from_secs(5),
        )
        .expect("command answers");
        assert_eq!(out.stdout, b"name|a b 'safe'");
    }

    #[cfg(unix)]
    #[test]
    fn output_with_stderr_with_deadline_collects_both_streams() {
        let dir = tempfile::tempdir().unwrap();
        let present = dir.path().join("present.txt");
        std::fs::write(&present, b"out").unwrap();
        let missing = dir.path().join("missing.txt");
        let present_arg = present.to_string_lossy().into_owned();
        let missing_arg = missing.to_string_lossy().into_owned();
        let out = output_with_stderr_with_deadline(
            "cat",
            &[&present_arg, &missing_arg],
            std::time::Duration::from_secs(5),
        )
        .expect("command answers");
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(out.stdout, b"out");
        assert!(!out.stderr.is_empty(), "cat reports the missing file on stderr");
    }

    #[cfg(unix)]
    #[test]
    fn output_with_deadline_kills_a_stalled_command() {
        // The query must END at the deadline, not hang the caller: a wedged
        // systemd user manager is exactly this shape.
        let started = std::time::Instant::now();
        let out = output_with_deadline("sh", &["-c", "sleep 30"], std::time::Duration::from_millis(100));
        assert!(out.is_none(), "a stalled query reads as unknown");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the deadline must end the wait: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn output_with_deadline_reports_an_unrunnable_program() {
        assert!(
            output_with_deadline("cola-no-such-program-xyz", &[], std::time::Duration::from_secs(1))
                .is_none(),
            "a missing program is unknown, not a panic"
        );
    }

    #[cfg(unix)]
    #[test]
    fn output_with_deadline_does_not_wait_for_a_descendant_holding_stdout() {
        // The direct child exits immediately after starting a background
        // process that inherits stdout. Draining a pipe would block until that
        // descendant exits; the file capture returns as soon as the direct
        // child is gone.
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let script = format!("sleep 30 & echo $! > {}; printf started", pidfile.display());
        let started = std::time::Instant::now();
        let out = output_with_deadline("sh", &["-c", &script], std::time::Duration::from_secs(5))
            .expect("the direct child answered");
        assert_eq!(out.stdout, b"started");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the descendant must not extend the bound: {:?}",
            started.elapsed()
        );
        if let Ok(pid) = std::fs::read_to_string(&pidfile) {
            let _ = std::process::Command::new("kill").arg(pid.trim()).status();
        }
    }

    /// The captured output can hold a unit's `Environment=` secrets, so the
    /// file must not be readable by another local account while it exists.
    #[cfg(unix)]
    #[test]
    fn the_query_capture_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let (file, path) = private_temp_file().expect("a temp file");
        let mode = file.metadata().unwrap().permissions().mode();
        drop(file);
        let _ = std::fs::remove_file(&path);
        assert_eq!(mode & 0o077, 0, "group/other bits: {:o}", mode & 0o777);
    }
}
