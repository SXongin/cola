//! Boot-time autostart registration: `cola autostart enable|disable|status`.
//! `disable` also stops the instance first (ADR-0039), through
//! [`supervisor_stop_command`] when an Autostart registration is installed —
//! including a supervised instance that never took the Singleton Lock (still
//! starting up, or crash-looping; see [`supervisor_is_active`]).
//!
//! cola is a long-lived daemon; `autostart` registers the OS launcher that
//! starts it at boot/login. Linux and macOS launch the companion supervisor
//! (`cola companion run`), which starts the shared Codex daemon and supervises
//! cola; Windows registers the no-console `cola-companion.exe` launcher (or
//! falls back to `cola` itself). Logs and config resolve from `~/.cola`, so the
//! launcher needs no per-session flags.
//!
//! Per platform (ADR-0013, ADR-0136, ADR-0140, ADR-0141):
//! - Linux: a systemd **user** unit (`~/.config/systemd/user/cola.service`),
//!   enabled with `systemctl --user`, plus a `loginctl enable-linger` hint so
//!   the service runs without a logged-in desktop session. The installer's PATH
//!   and set `CODEX_HOME` are snapshotted into the unit because systemd's
//!   default PATH omits `~/.cargo/bin`, `~/.bun/bin`, etc. where `opencode`
//!   may live.
//! - macOS: a LaunchAgent (`~/Library/LaunchAgents/com.cola.bot.plist`) running
//!   `cola companion run` with a PATH/CODEX_HOME environment snapshot.
//! - Windows: an `HKCU\...\Run` registry value pointing at `cola-companion.exe`.

use anyhow::Context;

/// How long a supervisor state query (`systemctl --user is-active|is-enabled`,
/// `launchctl print`) may run before it is killed. `cola status`/`doctor` are
/// fast one-shot snapshots (ADR-0081); a wedged user manager must read as
/// unknown, never hang them (issue #716).
const SUPERVISOR_QUERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The subcommands of `cola autostart`.
#[derive(Debug, Clone, Copy, clap::Subcommand)]
pub enum AutostartAction {
    /// Register cola to start at boot/login.
    Enable,
    /// Stop the running cola instance, then remove the boot-time registration
    /// (ADR-0039).
    Disable {
        /// Skip the confirmation prompt before stopping a running instance.
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Show whether cola is registered to start at boot.
    Status,
}

pub fn run(action: AutostartAction) -> anyhow::Result<()> {
    match action {
        AutostartAction::Enable => enable(),
        AutostartAction::Disable { yes } => disable(yes),
        AutostartAction::Status => status(),
    }
}

/// The command that restarts a running cola through its OS supervisor, when one
/// is registered for this platform (systemd user unit / launchd agent).
/// `None` when there is no supervisor (Windows' `Run` key has no restart
/// facility) or none is installed. Used by the self-update CLI (ADR-0015) so
/// the restarted daemon stays supervised instead of dying with the terminal.
pub(crate) fn supervisor_restart_command() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        linux::supervisor_restart_command()
    }
    #[cfg(target_os = "macos")]
    {
        macos::supervisor_restart_command()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// The command that stops a running cola through its OS supervisor, when one
/// is registered for this platform. `None` when there is no supervisor
/// (Windows' `Run` key only launches) or none is installed. Stop must go
/// through the supervisor: a launchd agent with `KeepAlive` would respawn a
/// directly-killed process (ADR-0039).
pub(crate) fn supervisor_stop_command() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        linux::supervisor_stop_command()
    }
    #[cfg(target_os = "macos")]
    {
        macos::supervisor_stop_command()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// The PATH a registered autostart supervisor gives the daemon, as far as it
/// can be established.
///
/// `cola doctor` must search THIS path for `opencode`, not the invoking shell's
/// (issue #717): the daemon runs under the unit's snapshotted
/// `Environment=PATH=` (Linux) or launchd's default (macOS), so a binary that
/// only the shell can see is exactly the false green the check exists to catch.
pub(crate) enum SupervisorPath {
    /// Nothing is registered: the caller's PATH applies.
    NotRegistered,
    /// The PATH the registered supervisor gives the daemon.
    Known(String),
    /// A registration exists but its merged PATH could not be read. `base` is
    /// its file's own `Environment=PATH=`, for the report only — a drop-in may
    /// override it, so it must not decide the check.
    Unknown { base: Option<String> },
}

/// See [`SupervisorPath`].
pub(crate) fn supervisor_path() -> SupervisorPath {
    #[cfg(target_os = "linux")]
    {
        linux::supervisor_path()
    }
    #[cfg(target_os = "macos")]
    {
        macos::supervisor_path()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        // Windows' Run key inherits the user's environment; the caller's PATH
        // is the one the daemon gets.
        SupervisorPath::NotRegistered
    }
}

/// Whether the OS supervisor owns the process `pid` — i.e. the supervisor
/// started it, not the user's shell. `cola restart` uses the supervisor path
/// only then (ADR-0021/0039): restarting the unit while an unrelated manual
/// instance holds the Singleton Lock would start a process that cannot acquire
/// it, and `Restart=on-failure` would then crash-loop it. When this is `false`
/// the restart takes the direct path instead.
pub(crate) fn supervisor_owns(pid: i32) -> bool {
    #[cfg(target_os = "linux")]
    {
        linux::supervisor_owns(pid)
    }
    #[cfg(target_os = "macos")]
    {
        macos::supervisor_owns(pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        false
    }
}

/// Whether an Autostart registration is installed on this platform — the
/// platform artifact exists (systemd unit / launchd plist / Run-key value),
/// independent of whether a *supervisor restart* is available (Windows' Run key
/// has none). `cola status` reports this; `restart` uses
/// [`supervisor_restart_command`] instead.
///
/// `None` means the question could not be answered: the Linux/macOS checks are
/// file reads, but Windows shells out to `reg query`, whose timeout must read
/// as "unknown", never "not registered".
pub(crate) fn is_registered() -> Option<bool> {
    #[cfg(target_os = "linux")]
    {
        linux::is_registered()
    }
    #[cfg(target_os = "macos")]
    {
        macos::is_registered()
    }
    #[cfg(target_os = "windows")]
    {
        windows::is_registered()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        Some(false)
    }
}

/// Whether the registered supervisor currently runs the unit: systemd
/// `active`/`activating`/`reloading`, or a loaded launchd agent. `None` when the
/// query could not answer within its bound — `cola status` reports that as
/// unknown, and `stop` treats it as not-active (ADR-0039: an inactive or
/// unloaded unit is never poked). Always `Some(false)` when no supervisor
/// exists for this platform (ADR-0039 update).
pub(crate) fn supervisor_is_active() -> Option<bool> {
    #[cfg(target_os = "linux")]
    {
        linux::supervisor_is_active()
    }
    #[cfg(target_os = "macos")]
    {
        macos::supervisor_is_active()
    }
    #[cfg(target_os = "windows")]
    {
        windows::supervisor_is_active()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        Some(false)
    }
}

/// The executable path a registered supervisor would start cola from — the
/// systemd unit's `ExecStart` / the launchd agent's `ProgramArguments`.
/// `None` when no supervisor is installed (or its binary cannot be parsed).
/// The self-update flow compares this against the binary it just replaced so an
/// ExecStart path mismatch surfaces as a warning instead of a silent stale
/// daemon after the supervisor restart.
pub(crate) fn supervisor_binary_path() -> Option<std::path::PathBuf> {
    #[cfg(target_os = "linux")]
    {
        linux::supervisor_binary_path()
    }
    #[cfg(target_os = "macos")]
    {
        macos::supervisor_binary_path()
    }
    #[cfg(target_os = "windows")]
    {
        windows::supervisor_binary_path()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        None
    }
}

/// Whether the installed Linux systemd user unit or macOS LaunchAgent launches
/// the companion supervisor (`cola companion run`) rather than cola directly.
/// `None` when no registration is installed, it cannot be parsed, or the
/// platform has no such distinction.
pub(crate) fn supervisor_launches_companion() -> Option<bool> {
    #[cfg(target_os = "linux")]
    {
        linux::launches_companion()
    }
    #[cfg(target_os = "macos")]
    {
        macos::launches_companion()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// The absolute path of the running cola binary — what the launcher starts.
fn exe_path() -> anyhow::Result<String> {
    let exe = std::env::current_exe().context("cannot resolve own executable path")?;
    let s = exe.to_string_lossy().into_owned();
    anyhow::ensure!(!s.trim().is_empty(), "empty executable path");
    Ok(s)
}

/// Read a supervisor config file and map its executable entry to a path
/// (systemd `ExecStart=` / launchd `ProgramArguments`), shared by the
/// platform-specific parsers. Windows reads its `Run`-key value instead, so
/// this has no caller there.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn parse_supervisor_binary(
    path: &std::path::Path,
    parse: fn(&str) -> Option<String>,
) -> Option<std::path::PathBuf> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|content| parse(&content).map(std::path::PathBuf::from))
}

/// Parse the `PATH` assignment from a systemd unit's `Environment=` lines — the
/// PATH the unit gives the daemon at start. systemd accepts one assignment per
/// line or several on one (`Environment="A=1 B=2"`); a later `PATH=` overrides
/// an earlier one, matching systemd's assignment semantics.
#[cfg(target_os = "linux")]
pub(crate) fn parse_environment_path(content: &str) -> Option<String> {
    let mut path = None;
    for line in content.lines() {
        let Some(rest) = line.trim().strip_prefix("Environment=") else {
            continue;
        };
        for assignment in split_environment_assignments(rest.trim()) {
            if let Some(value) = assignment.strip_prefix("PATH=") {
                path = Some(unescape_systemd_value(value));
            }
        }
    }
    path
}

/// Split one `Environment=` line's assignment list on unquoted whitespace,
/// dropping the quotes that group a value (`PATH="/a b"` → `PATH=/a b`).
/// Backslash escapes are not interpreted; the generated unit needs neither.
#[cfg(target_os = "linux")]
fn split_environment_assignments(text: &str) -> Vec<String> {
    let mut assignments = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for ch in text.chars() {
        match ch {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !current.is_empty() {
                    assignments.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        assignments.push(current);
    }
    assignments
}

/// Decode the systemd escapes this module writes: literal `%%`, plus `\\`
/// and `\"` inside quoted values.
#[cfg(target_os = "linux")]
pub(crate) fn unescape_systemd_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '%' if chars.peek() == Some(&'%') => {
                chars.next();
                out.push('%');
            }
            '\\' => match chars.peek().copied() {
                Some('\\') => {
                    chars.next();
                    out.push('\\');
                }
                Some('"') => {
                    chars.next();
                    out.push('"');
                }
                _ => out.push('\\'),
            },
            other => out.push(other),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Linux: systemd user unit
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::path::PathBuf;

    const UNIT_NAME: &str = "cola.service";

    fn unit_path() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".config")
            .join("systemd")
            .join("user")
            .join(UNIT_NAME)
    }

    /// Whether the user unit is installed (its file exists).
    pub(super) fn is_registered() -> Option<bool> {
        Some(unit_path().exists())
    }

    /// systemd's default `PATH` when a unit sets none. `cola autostart enable`
    /// always writes one, so this only covers a hand-written unit.
    const SYSTEMD_DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

    /// The PATH the installed unit gives the daemon. The merged unit view from
    /// systemd itself is authoritative — it includes drop-ins, which a parse of
    /// the file `enable` wrote would miss. `EnvironmentFile=` values are applied
    /// at exec time and override `Environment=`, so any such file makes the
    /// effective PATH unknowable here: report unknown rather than guess. A unit
    /// that sets no PATH inherits the user manager's environment, and only when
    /// the manager defines none does systemd's built-in default apply. When a
    /// query cannot answer, the result is unknown; the caller's PATH is never
    /// searched while a unit is installed.
    pub(super) fn supervisor_path() -> SupervisorPath {
        let path = unit_path();
        if !path.exists() {
            return SupervisorPath::NotRegistered;
        }
        let base = || {
            std::fs::read_to_string(&path)
                .ok()
                .and_then(|content| parse_environment_path(&content))
        };
        match reads_environment_files() {
            Some(false) => {}
            Some(true) | None => return SupervisorPath::Unknown { base: base() },
        }
        match systemd_environment_path() {
            // The merged unit sets a PATH.
            Some(Some(env_path)) => SupervisorPath::Known(env_path),
            // The unit sets none: the service inherits the user manager's
            // environment (e.g. `systemctl --user set-environment PATH=…`),
            // and only then systemd's built-in default. Ask the manager.
            Some(None) => match manager_environment_path() {
                Some(Some(manager_path)) => SupervisorPath::Known(manager_path),
                Some(None) => SupervisorPath::Known(SYSTEMD_DEFAULT_PATH.to_string()),
                None => SupervisorPath::Unknown { base: base() },
            },
            None => SupervisorPath::Unknown { base: base() },
        }
    }

    /// The user manager's own `PATH` (`systemctl --user show-environment`). A
    /// unit with no explicit PATH inherits it, so it is the service's effective
    /// PATH. `Some(None)` means the manager defines none (systemd's built-in
    /// default applies); the outer `None` means the query could not answer.
    fn manager_environment_path() -> Option<Option<String>> {
        let out = crate::process::output_with_deadline(
            "systemctl",
            &["--user", "show-environment"],
            SUPERVISOR_QUERY_TIMEOUT,
        )?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        Some(
            text.lines()
                .find_map(|line| line.strip_prefix("PATH=").map(str::to_string)),
        )
    }

    /// Whether the unit reads any `EnvironmentFile=` (listed by systemd,
    /// drop-ins included). `None` when the query cannot answer; callers treat
    /// that as unknown, never as "no files".
    fn reads_environment_files() -> Option<bool> {
        let out = crate::process::output_with_deadline(
            "systemctl",
            &[
                "--user",
                "show",
                UNIT_NAME,
                "--property=EnvironmentFiles",
                "--value",
            ],
            SUPERVISOR_QUERY_TIMEOUT,
        )?;
        if !out.status.success() {
            return None;
        }
        Some(out.stdout.iter().any(|byte| !byte.is_ascii_whitespace()))
    }

    /// The merged unit's `PATH` as systemd reports it (drop-ins included):
    /// `Some(Some(path))` when it sets one, `Some(None)` when it sets none, and
    /// the outer `None` when the query cannot run or times out. `systemctl show`
    /// reflects the loaded unit configuration; `EnvironmentFile=` contents are
    /// read at exec time and are not part of this property.
    fn systemd_environment_path() -> Option<Option<String>> {
        let out = crate::process::output_with_deadline(
            "systemctl",
            &["--user", "show", UNIT_NAME, "--property=Environment", "--value"],
            SUPERVISOR_QUERY_TIMEOUT,
        )?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        Some(
            split_environment_assignments(text.trim())
                .into_iter()
                .filter_map(|assignment| assignment.strip_prefix("PATH=").map(str::to_string))
                .next_back(),
        )
    }

    /// Whether systemd owns `pid`: the unit stamps `INVOCATION_ID` into every
    /// process it starts, and `SYSTEMD_EXEC_PID` names the main one. Both must
    /// hold, the same pair `update::supervisor_restart_code` checks for itself.
    pub(super) fn supervisor_owns(pid: i32) -> bool {
        let Some(env) = crate::process::environ(pid) else {
            return false;
        };
        let mut invocation = false;
        let mut exec_pid = false;
        for kv in &env {
            if kv.starts_with("INVOCATION_ID=") {
                invocation = true;
            }
            if let Some(v) = kv.strip_prefix("SYSTEMD_EXEC_PID=") {
                exec_pid = v.trim() == pid.to_string();
            }
        }
        invocation && exec_pid
    }

    /// systemd ExecStart accepts a path unquoted; quote only when it contains
    /// spaces so a relocated binary still parses.
    fn systemd_quote(path: &str) -> String {
        let escaped = path.replace('%', "%%");
        if path.contains(char::is_whitespace) {
            format!("\"{escaped}\"")
        } else {
            escaped
        }
    }

    /// Build one `Environment=` line, quoting the assignment when the value
    /// contains whitespace or systemd quoting characters, and escaping `%`
    /// because systemd expands specifiers inside `Environment=` values.
    fn environment_line(name: &str, value: &str) -> String {
        let escaped = value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%");
        if value.chars().any(char::is_whitespace) || value.contains(['"', '\\']) {
            format!("Environment=\"{name}={escaped}\"")
        } else {
            format!("Environment={name}={escaped}")
        }
    }

    fn unit_content(exe: &str, path_snapshot: &str, codex_home: Option<&str>) -> anyhow::Result<String> {
        for (name, value) in [
            ("ExecStart", exe),
            ("PATH", path_snapshot),
            ("CODEX_HOME", codex_home.unwrap_or_default()),
        ] {
            anyhow::ensure!(
                !value.contains(['\n', '\r', '\0']),
                "{name} contains a line break or NUL and cannot be written to a systemd unit"
            );
        }
        let mut environment = environment_line("PATH", path_snapshot);
        if let Some(codex_home) = codex_home.filter(|value| !value.is_empty()) {
            environment.push('\n');
            environment.push_str(&environment_line("CODEX_HOME", codex_home));
        }
        Ok(format!(
            "[Unit]\n\
             Description=cola companion supervisor (OpenCode/Codex to Feishu)\n\
             After=network.target\n\n\
             [Service]\n\
             Type=simple\n\
             ExecStart={} companion run\n\
             KillMode=process\n\
             Restart=on-failure\n\
             RestartSec=5\n\
             {}\n\n\
             [Install]\n\
             WantedBy=default.target\n",
            systemd_quote(exe),
            environment
        ))
    }

    pub(super) fn enable() -> anyhow::Result<()> {
        let exe = exe_path()?;
        let path = unit_path();
        let was_legacy = path.exists() && launches_companion() == Some(false);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).context("create systemd user dir")?;
        }
        let path_snapshot = std::env::var("PATH").unwrap_or_default();
        let codex_home = std::env::var("CODEX_HOME").ok();
        let unit = unit_content(&exe, &path_snapshot, codex_home.as_deref())?;
        std::fs::write(&path, unit).with_context(|| format!("write {}", path.display()))?;
        run_ok("systemctl", &["--user", "daemon-reload"], "daemon-reload")?;
        run_ok("systemctl", &["--user", "enable", UNIT_NAME], "enable")?;
        println!(
            "cola autostart enabled: {} (ExecStart={} companion run)\n\
             supervisor: systemd 用户单元登录时先启动共享 Codex app-server daemon，再监督 cola\n\
             提示: 无头环境（无桌面登录）请运行 `loginctl enable-linger $USER` 让用户服务开机即起。",
            path.display(),
            exe
        );
        if was_legacy {
            println!(
                "提示: 已将旧单元更新为 companion supervisor；若服务已在运行，请运行 \
                 `systemctl --user restart {UNIT_NAME}` 使新单元立即生效。"
            );
        }
        Ok(())
    }

    pub(super) fn disable() -> anyhow::Result<()> {
        let path = unit_path();
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "disable", UNIT_NAME])
            .status();
        let _ = std::fs::remove_file(&path);
        if !path.exists() {
            println!("cola autostart disabled: {}", path.display());
        } else {
            anyhow::bail!("failed to remove {}", path.display());
        }
        Ok(())
    }

    pub(super) fn status() -> anyhow::Result<()> {
        let path = unit_path();
        if !path.exists() {
            println!("cola autostart: not installed ({} absent)", path.display());
            return Ok(());
        }
        println!("cola autostart: installed at {}", path.display());
        let companion = launches_companion();
        match companion {
            Some(true) => println!("  launch: companion supervisor (ExecStart runs `cola companion run`)"),
            Some(false) => println!(
                "  launch: legacy cola (ExecStart does not run `cola companion run`; re-run \
                 `cola autostart enable` to schedule the shared Codex app-server daemon)"
            ),
            None => println!("  launch: could not parse ExecStart from the unit"),
        }
        let out = crate::process::output_with_deadline(
            "systemctl",
            &["--user", "is-enabled", UNIT_NAME],
            SUPERVISOR_QUERY_TIMEOUT,
        );
        match out {
            Some(o) if o.status.success() => {
                println!(
                    "  systemd: enabled ({})",
                    String::from_utf8_lossy(&o.stdout).trim()
                );
            }
            _ => println!(
                "  systemd: could not query `systemctl --user is-enabled` (no systemd user session, or the query timed out)"
            ),
        }
        if companion == Some(true) {
            match crate::companion::running_supervisor_pid() {
                Some(pid) => println!("  companion supervisor: running (PID {pid})"),
                None => println!(
                    "  companion supervisor: not running — run `systemctl --user start {UNIT_NAME}` \
                     or sign in again"
                ),
            }
        }
        Ok(())
    }

    fn run_ok(prog: &str, args: &[&str], what: &str) -> anyhow::Result<()> {
        let status = std::process::Command::new(prog)
            .args(args)
            .status()
            .with_context(|| format!("cannot run `{prog}` — is systemd user session available? ({what})"))?;
        anyhow::ensure!(status.success(), "`{prog} {what}` failed with {}", status);
        Ok(())
    }

    /// The command that restarts a running cola via systemd, when the user unit
    /// is installed (`cola autostart enable` wrote it).
    pub(super) fn supervisor_restart_command() -> Option<String> {
        unit_path()
            .exists()
            .then(|| format!("systemctl --user restart {UNIT_NAME}"))
    }

    /// The command that stops a running cola via systemd, when the user unit is
    /// installed.
    pub(super) fn supervisor_stop_command() -> Option<String> {
        unit_path()
            .exists()
            .then(|| format!("systemctl --user stop {UNIT_NAME}"))
    }

    /// Whether systemd has the unit active or activating. The printed state is
    /// authoritative — `is-active`'s exit status for an activating unit is not
    /// stable across versions — and a query that cannot run or does not answer
    /// within [`SUPERVISOR_QUERY_TIMEOUT`] is `None` (unknown), never `false`.
    pub(super) fn supervisor_is_active() -> Option<bool> {
        let out = crate::process::output_with_deadline(
            "systemctl",
            &["--user", "is-active", UNIT_NAME],
            SUPERVISOR_QUERY_TIMEOUT,
        )?;
        Some(parse_is_active(&out.stdout))
    }

    fn parse_is_active(stdout: &[u8]) -> bool {
        matches!(
            String::from_utf8_lossy(stdout).trim(),
            "active" | "activating" | "reloading"
        )
    }

    /// Split one `ExecStart=` value into arguments, honouring the double
    /// quotes `systemd_quote` adds around a path with spaces.
    fn exec_start_args(content: &str) -> Option<Vec<String>> {
        let value = content
            .lines()
            .find_map(|line| line.trim().strip_prefix("ExecStart="))?
            .trim();
        let mut args = Vec::new();
        let mut current = String::new();
        let mut quoted = false;
        for ch in value.chars() {
            match ch {
                '"' => quoted = !quoted,
                c if c.is_whitespace() && !quoted => {
                    if !current.is_empty() {
                        args.push(std::mem::take(&mut current));
                    }
                }
                c => current.push(c),
            }
        }
        if !current.is_empty() {
            args.push(current);
        }
        Some(args.into_iter().map(|arg| unescape_systemd_value(&arg)).collect())
    }

    /// Whether the unit's `ExecStart=` launches the companion supervisor.
    fn runs_companion(content: &str) -> bool {
        let args = exec_start_args(content).unwrap_or_default();
        args.get(1).is_some_and(|arg| arg == "companion") && args.get(2).is_some_and(|arg| arg == "run")
    }

    /// Parse the executable from a systemd unit's `ExecStart=` line. The
    /// generated unit quotes paths with spaces (`systemd_quote`); arguments
    /// after the executable are ignored.
    fn parse_exec_start(content: &str) -> Option<String> {
        exec_start_args(content)?.into_iter().next()
    }

    /// Whether the installed unit launches `cola companion run`.
    pub(super) fn launches_companion() -> Option<bool> {
        let raw = std::fs::read_to_string(unit_path()).ok()?;
        Some(runs_companion(&raw))
    }

    /// The binary path the installed systemd unit would start.
    pub(super) fn supervisor_binary_path() -> Option<std::path::PathBuf> {
        parse_supervisor_binary(&unit_path(), parse_exec_start)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn sample_unit(exe: &str) -> String {
            format!(
                "[Unit]\n\
                 Description=cola bridge bot (OpenCode to Feishu)\n\n\
                 [Service]\n\
                 Type=simple\n\
                 ExecStart={}\n\
                 Restart=on-failure\n",
                exe
            )
        }

        #[test]
        fn parse_exec_start_plain_path() {
            assert_eq!(
                parse_exec_start(&sample_unit("/home/u/.local/bin/cola")).as_deref(),
                Some("/home/u/.local/bin/cola")
            );
        }

        #[test]
        fn parse_exec_start_quoted_path_with_spaces() {
            assert_eq!(
                parse_exec_start(&sample_unit("\"/home/u/my apps/cola\"")).as_deref(),
                Some("/home/u/my apps/cola")
            );
        }

        #[test]
        fn parse_exec_start_takes_first_word_of_args() {
            assert_eq!(
                parse_exec_start(&sample_unit("/usr/bin/cola --config /etc/cola.toml")).as_deref(),
                Some("/usr/bin/cola")
            );
            assert_eq!(
                parse_exec_start(&sample_unit("/usr/bin/cola companion run")).as_deref(),
                Some("/usr/bin/cola")
            );
        }

        #[test]
        fn parse_exec_start_handles_a_quoted_path_with_arguments() {
            let unit = sample_unit("\"/home/u/my apps/cola\" companion run");
            assert_eq!(parse_exec_start(&unit).as_deref(), Some("/home/u/my apps/cola"));
            assert!(runs_companion(&unit));
        }

        #[test]
        fn generated_unit_runs_the_companion_supervisor_without_cgroup_killing_daemon() {
            let unit = super::unit_content("/usr/bin/cola", "/usr/bin", None).unwrap();
            assert!(unit.contains("ExecStart=/usr/bin/cola companion run"), "{unit}");
            assert!(unit.contains("KillMode=process"), "{unit}");
            assert!(runs_companion(&unit));
            assert_eq!(parse_exec_start(&unit).as_deref(), Some("/usr/bin/cola"));
        }

        #[test]
        fn legacy_unit_is_not_misread_as_companion_supervisor() {
            let unit = sample_unit("/usr/bin/cola");
            assert!(!runs_companion(&unit));
        }

        #[test]
        fn generated_unit_snapshots_codex_home_for_the_supervisor() {
            let unit = super::unit_content("/usr/bin/cola", "/usr/bin", Some("/data/codex")).unwrap();
            assert!(unit.contains("Environment=CODEX_HOME=/data/codex"), "{unit}");
            assert!(unit.contains("Environment=PATH=/usr/bin"), "{unit}");
            let quoted = super::unit_content("/usr/bin/cola", "/bin", Some("/data/my codex")).unwrap();
            assert!(
                quoted.contains("Environment=\"CODEX_HOME=/data/my codex\""),
                "{quoted}"
            );
            let absent = super::unit_content("/usr/bin/cola", "/usr/bin", None).unwrap();
            assert!(!absent.contains("CODEX_HOME"), "{absent}");
        }

        #[test]
        fn generated_unit_escapes_systemd_specifiers_in_snapshots() {
            let unit = super::unit_content("/opt/100%/cola", "/bin/%h/bin", Some("/srv/codex/%n")).unwrap();
            assert!(unit.contains("Environment=CODEX_HOME=/srv/codex/%%n"), "{unit}");
            assert!(!unit.contains("/srv/codex/%n"), "{unit}");
            assert!(unit.contains("Environment=PATH=/bin/%%h/bin"), "{unit}");
            assert_eq!(
                parse_exec_start(&unit).as_deref(),
                Some("/opt/100%/cola"),
                "ExecStart parser mirrors the writer's percent escaping"
            );
            assert_eq!(
                crate::autostart::parse_environment_path(&unit).as_deref(),
                Some("/bin/%h/bin"),
                "PATH parser mirrors the writer's percent escaping"
            );
        }

        #[test]
        fn generated_unit_rejects_line_breaks_in_snapshot_values() {
            for (path, codex_home) in [
                ("/usr/bin", Some("/srv/codex\nnext")),
                ("/usr/bin", Some("/srv/codex\rnext")),
                ("/usr/bin", Some("/srv/codex\0next")),
                ("/usr/bin\nnext", Some("/srv/codex")),
                ("/usr/bin\nnext", None),
            ] {
                let error = super::unit_content("/usr/bin/cola", path, codex_home)
                    .expect_err("line breaks must not reach the unit file");
                assert!(error.to_string().contains("line break"), "{error}");
            }
        }

        #[test]
        fn parse_exec_start_missing_line_is_none() {
            assert_eq!(parse_exec_start("[Unit]\nDescription=no exec\n"), None);
        }

        #[test]
        fn parse_is_active_accepts_running_states_only() {
            assert!(parse_is_active(b"active\n"));
            assert!(parse_is_active(b"activating\n"));
            assert!(parse_is_active(b"reloading\n"));
            assert!(!parse_is_active(b"inactive\n"));
            assert!(!parse_is_active(b"failed\n"));
            assert!(!parse_is_active(b""));
            assert!(!parse_is_active(
                b"Failed to connect to user scope bus via local transport\n"
            ));
        }

        #[test]
        fn parse_environment_path_reads_the_generated_unit() {
            // What `cola autostart enable` writes: one `Environment=PATH=` line.
            let unit = super::unit_content("/usr/bin/cola", "/home/u/.bun/bin:/usr/bin", None).unwrap();
            assert_eq!(
                crate::autostart::parse_environment_path(&unit).as_deref(),
                Some("/home/u/.bun/bin:/usr/bin")
            );
        }

        #[test]
        fn parse_environment_path_reads_quoted_values() {
            assert_eq!(
                crate::autostart::parse_environment_path("[Service]\nEnvironment=\"PATH=/a:/b\"\n")
                    .as_deref(),
                Some("/a:/b")
            );
            // Per-assignment quoting inside a mixed line, spaces included.
            assert_eq!(
                crate::autostart::parse_environment_path("Environment=A=1 PATH=\"/a b:/c\" B=2\n").as_deref(),
                Some("/a b:/c")
            );
        }

        #[test]
        fn parse_environment_path_takes_the_last_assignment() {
            // systemd applies later assignments last; the last PATH wins.
            let unit = "Environment=A=1 PATH=/first\nEnvironment=PATH=/second\n";
            assert_eq!(
                crate::autostart::parse_environment_path(unit).as_deref(),
                Some("/second")
            );
        }

        #[test]
        fn declined_disable_still_stops_the_companion_supervisor() {
            use std::cell::Cell;

            let companion = Cell::new(false);
            let unregistered = Cell::new(false);
            super::super::disable_with(
                false,
                || Ok(false),
                |_| Ok(crate::StopOutcome::Declined),
                || {
                    companion.set(true);
                    Ok(())
                },
                || {
                    unregistered.set(true);
                    Ok(())
                },
            )
            .expect("disable with declined stop");
            assert!(
                companion.get(),
                "a declined stop must still stop the companion supervisor"
            );
            assert!(unregistered.get(), "autostart must still be unregistered");
        }

        #[test]
        fn no_holder_disable_still_stops_the_companion_supervisor() {
            use std::cell::Cell;
            let companion = Cell::new(false);
            super::super::disable_with(
                true,
                || Ok(true),
                |_| Ok(crate::StopOutcome::NotRunning),
                || {
                    companion.set(true);
                    Ok(())
                },
                || Ok(()),
            )
            .expect("disable with no holder");
            assert!(
                companion.get(),
                "disable must stop a supervisor in its startup window"
            );
        }

        #[test]
        fn parse_environment_path_is_none_without_an_assignment() {
            assert_eq!(
                crate::autostart::parse_environment_path("[Service]\nExecStart=/usr/bin/cola\n"),
                None
            );
            assert_eq!(
                crate::autostart::parse_environment_path("Environment=HOME=/home/u\n"),
                None
            );
        }

        use super::super::{WindowsEnablePlan, windows_enable_finish, windows_enable_plan};
        use std::cell::{Cell, RefCell};
        use std::path::{Path, PathBuf};

        #[test]
        fn enable_plan_prefers_the_sibling_companion_launcher() {
            let cola = Path::new("/Apps/cola.exe");
            let plan = windows_enable_plan(cola, true);
            assert_eq!(plan.launcher, PathBuf::from("/Apps/cola-companion.exe"));
            assert!(plan.is_companion);
            assert_eq!(plan.run_data, "\"/Apps/cola-companion.exe\"");
        }

        #[test]
        fn enable_plan_falls_back_to_cola_without_the_launcher() {
            let cola = Path::new("/Apps/cola.exe");
            let plan = windows_enable_plan(cola, false);
            assert_eq!(plan.launcher, cola);
            assert!(!plan.is_companion);
            assert_eq!(plan.run_data, "\"/Apps/cola.exe\"");
        }

        #[test]
        fn enable_registers_the_launcher_and_starts_the_companion_hidden() {
            let cola = Path::new("/Apps/cola.exe");
            let plan = windows_enable_plan(cola, true);
            let registered = RefCell::new(None::<WindowsEnablePlan>);
            let spawned = RefCell::new(None::<PathBuf>);
            let polled = Cell::new(false);
            windows_enable_finish(
                &plan,
                |plan| {
                    registered.replace(Some(plan.clone()));
                    Ok(())
                },
                |path| {
                    spawned.replace(Some(path.to_path_buf()));
                    Ok(())
                },
                || {
                    polled.set(true);
                    Some(42)
                },
            )
            .unwrap();
            assert_eq!(registered.into_inner(), Some(plan.clone()));
            assert_eq!(
                spawned.into_inner(),
                Some(PathBuf::from("/Apps/cola-companion.exe")),
                "the companion branch must still spawn the hidden launcher"
            );
            assert!(polled.get(), "the immediate-start path waits for the supervisor");
        }

        #[test]
        fn enable_fallback_does_not_spawn_the_companion_launcher() {
            let cola = Path::new("/Apps/cola.exe");
            let plan = windows_enable_plan(cola, false);
            let spawned = Cell::new(false);
            windows_enable_finish(
                &plan,
                |_| Ok(()),
                |_| {
                    spawned.set(true);
                    Ok(())
                },
                || panic!("fallback must not poll for a companion supervisor"),
            )
            .unwrap();
            assert!(!spawned.get(), "fallback must not spawn a companion launcher");
        }
    }
}

// ---------------------------------------------------------------------------
// macOS: LaunchAgent
// ---------------------------------------------------------------------------

#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod macos {
    use super::*;
    use std::path::PathBuf;

    const LABEL: &str = "com.cola.bot";
    const PLIST: &str = "com.cola.bot.plist";

    fn plist_path() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Library")
            .join("LaunchAgents")
            .join(PLIST)
    }

    /// Whether the LaunchAgent plist is installed (its file exists).
    pub(super) fn is_registered() -> Option<bool> {
        Some(plist_path().exists())
    }

    /// launchd's default `PATH` for an agent whose environment sets none.
    const LAUNCHD_DEFAULT_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

    /// The PATH the installed agent gives the daemon. The plist snapshot wins
    /// because `enable` writes it explicitly; a legacy hand-written plist with
    /// no environment falls back to the launchd user domain's own `PATH`
    /// (`launchctl getenv PATH`), then launchd's built-in default.
    pub(super) fn supervisor_path() -> SupervisorPath {
        let path = plist_path();
        if !path.exists() {
            return SupervisorPath::NotRegistered;
        }
        let content = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(_) => return SupervisorPath::Unknown { base: None },
        };
        if let Some(snapshot) = parse_plist_environment(&content, "PATH") {
            return SupervisorPath::Known(snapshot);
        }
        match launchd_environment_path() {
            Some(Some(path)) => SupervisorPath::Known(path),
            Some(None) => SupervisorPath::Known(LAUNCHD_DEFAULT_PATH.to_string()),
            None => SupervisorPath::Unknown { base: None },
        }
    }

    /// The launchd user domain's `PATH` (`launchctl getenv PATH`). `Some(None)`
    /// means the domain sets none (launchd's default applies); the outer `None`
    /// means the query could not answer.
    fn launchd_environment_path() -> Option<Option<String>> {
        let out =
            crate::process::output_with_deadline("launchctl", &["getenv", "PATH"], SUPERVISOR_QUERY_TIMEOUT)?;
        if !out.status.success() {
            return None;
        }
        let value = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Some((!value.is_empty()).then_some(value))
    }

    /// Whether launchd owns `pid`: a job process carries its label in
    /// `XPC_SERVICE_NAME`, which children spawned by the supervisor inherit.
    pub(super) fn supervisor_owns(pid: i32) -> bool {
        crate::process::environ(pid)
            .is_some_and(|env| env.iter().any(|kv| kv == &format!("XPC_SERVICE_NAME={LABEL}")))
    }

    fn xml_escape(value: &str) -> String {
        value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
    }

    fn xml_unescape(value: &str) -> String {
        value
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&")
    }

    fn validate_value(name: &str, value: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            !value.contains(['\n', '\r', '\0']),
            "{name} contains a line break or NUL and cannot be written to a LaunchAgent plist"
        );
        Ok(())
    }

    fn plist_content(exe: &str, path_snapshot: &str, codex_home: Option<&str>) -> anyhow::Result<String> {
        validate_value("ProgramArguments", exe)?;
        validate_value("PATH", path_snapshot)?;
        if let Some(codex_home) = codex_home {
            validate_value("CODEX_HOME", codex_home)?;
        }
        let mut environment = format!(
            "    <key>PATH</key>\n        <string>{}</string>\n",
            xml_escape(path_snapshot)
        );
        if let Some(codex_home) = codex_home.filter(|value| !value.is_empty()) {
            environment.push_str(&format!(
                "        <key>CODEX_HOME</key>\n        <string>{}</string>\n",
                xml_escape(codex_home)
            ));
        }
        Ok(format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>companion</string>
        <string>run</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
{environment}    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#,
            exe = xml_escape(exe)
        ))
    }

    fn program_arguments(content: &str) -> Vec<String> {
        let Some(start) = content.find("<key>ProgramArguments</key>") else {
            return Vec::new();
        };
        let rest = &content[start..];
        let Some(open) = rest.find("<array>") else {
            return Vec::new();
        };
        let after_open = &rest[open + "<array>".len()..];
        let block = after_open.split("</array>").next().unwrap_or(after_open);
        let mut args = Vec::new();
        let mut slice = block;
        while let Some(start) = slice.find("<string>") {
            let after = &slice[start + "<string>".len()..];
            let Some(end) = after.find("</string>") else {
                break;
            };
            args.push(xml_unescape(after[..end].trim()));
            slice = &after[end + "</string>".len()..];
        }
        args
    }

    fn parse_plist_environment(content: &str, name: &str) -> Option<String> {
        let env_start = content.find("<key>EnvironmentVariables</key>")?;
        let env_rest = &content[env_start..];
        let dict_start = env_rest.find("<dict>")?;
        let env_dict = env_rest[dict_start..].split("</dict>").next()?;
        let key = format!("<key>{name}</key>");
        let value_start = env_dict.find(&key)?;
        let value_rest = &env_dict[value_start + key.len()..];
        let open = value_rest.find("<string>")?;
        let after = &value_rest[open + "<string>".len()..];
        let end = after.find("</string>")?;
        Some(xml_unescape(after[..end].trim()))
    }

    fn runs_companion(content: &str) -> bool {
        let args = program_arguments(content);
        args.get(1).is_some_and(|arg| arg == "companion") && args.get(2).is_some_and(|arg| arg == "run")
    }

    fn parse_program_arguments(content: &str) -> Option<String> {
        program_arguments(content).into_iter().next()
    }

    /// Whether the installed LaunchAgent launches `cola companion run`.
    pub(super) fn launches_companion() -> Option<bool> {
        let raw = std::fs::read_to_string(plist_path()).ok()?;
        Some(runs_companion(&raw))
    }

    fn uid() -> String {
        std::process::Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    }

    fn domain_target(uid: &str) -> String {
        format!("gui/{uid}")
    }

    fn service_target(uid: &str) -> String {
        format!("gui/{uid}/{LABEL}")
    }

    fn bootout_args(uid: &str) -> Vec<String> {
        vec!["bootout".to_string(), service_target(uid)]
    }

    fn bootstrap_args(uid: &str, plist: &str) -> Vec<String> {
        vec!["bootstrap".to_string(), domain_target(uid), plist.to_string()]
    }

    pub(super) fn enable() -> anyhow::Result<()> {
        let exe = exe_path()?;
        let path = plist_path();
        let was_legacy = path
            .exists()
            .then(|| std::fs::read_to_string(&path).ok())
            .flatten()
            .is_some_and(|raw| !runs_companion(&raw));
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).context("create LaunchAgents dir")?;
        }
        let path_snapshot = std::env::var("PATH").unwrap_or_default();
        let codex_home = std::env::var("CODEX_HOME").ok();
        let content = plist_content(&exe, &path_snapshot, codex_home.as_deref())?;
        std::fs::write(&path, content).with_context(|| format!("write {}", path.display()))?;
        let uid = uid();
        let plist = path.to_string_lossy().into_owned();
        // A loaded old agent would reject a second bootstrap; boot out only
        // this service (never the GUI domain) so other user jobs stay loaded.
        let _ = std::process::Command::new("launchctl")
            .args(bootout_args(&uid))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        let status = std::process::Command::new("launchctl")
            .args(bootstrap_args(&uid, &plist))
            .status()
            .with_context(|| "cannot run `launchctl`")?;
        if !status.success() {
            let fallback = std::process::Command::new("launchctl")
                .args(["load", "-w", &plist])
                .status();
            let loaded = matches!(fallback, Ok(status) if status.success());
            anyhow::ensure!(
                loaded,
                "`launchctl bootstrap` failed ({}); try `launchctl load -w {plist}`",
                status
            );
        }
        println!(
            "cola autostart enabled: {}\n  launch: {} companion run (登录时先启动共享 Codex daemon，再监督 cola)",
            path.display(),
            exe
        );
        if was_legacy {
            println!("提示: 已将旧 LaunchAgent 更新为 companion supervisor，并已重新加载。");
        }
        Ok(())
    }

    pub(super) fn disable() -> anyhow::Result<()> {
        // No bootout here: stopping is the caller's job — `disable` already ran
        // `supervisor_stop_command` (bootout) whenever it was warranted (a
        // lock-holder stop, or an active unit with no holder; ADR-0039), and
        // booting out here would kill an instance the user just declined to
        // stop. Removing the plist unregisters; in the declined case a
        // still-loaded agent goes away at logout.
        let path = plist_path();
        let _ = std::fs::remove_file(&path);
        if !path.exists() {
            println!("cola autostart disabled: {}", path.display());
        } else {
            anyhow::bail!("failed to remove {}", path.display());
        }
        Ok(())
    }

    pub(super) fn status() -> anyhow::Result<()> {
        let path = plist_path();
        if !path.exists() {
            println!("cola autostart: not installed ({} absent)", path.display());
            return Ok(());
        }
        println!("cola autostart: installed at {}", path.display());
        match launches_companion() {
            Some(true) => {
                println!("  launch: companion supervisor (ProgramArguments runs `cola companion run`)")
            }
            Some(false) => println!(
                "  launch: legacy cola (ProgramArguments does not run `cola companion run`; re-run \
                 `cola autostart enable` to schedule the shared Codex daemon)"
            ),
            None => println!("  launch: could not parse ProgramArguments from the plist"),
        }
        match supervisor_is_active() {
            Some(true) => println!("  launchd: loaded"),
            Some(false) => println!("  launchd: not loaded — run `cola autostart enable`"),
            None => println!("  launchd: could not query `launchctl print` (timed out)"),
        }
        if launches_companion() == Some(true) {
            match crate::companion::running_supervisor_pid() {
                Some(pid) => println!("  companion supervisor: running (PID {pid})"),
                None => println!(
                    "  companion supervisor: not running — run `launchctl kickstart -k gui/{}/{LABEL}` or sign in again",
                    uid()
                ),
            }
        }
        Ok(())
    }

    /// The command that restarts a running cola via launchd, when the agent is
    /// installed (`cola autostart enable` wrote the plist).
    pub(super) fn supervisor_restart_command() -> Option<String> {
        plist_path()
            .exists()
            .then(|| format!("launchctl kickstart -k gui/{}/{}", uid(), LABEL))
    }

    /// The command that stops a running cola via launchd, when the agent is
    /// installed. `bootout` is what actually terminates the agent's process —
    /// the one signal path launchd cannot respawn via `KeepAlive`.
    pub(super) fn supervisor_stop_command() -> Option<String> {
        plist_path()
            .exists()
            .then(|| format!("launchctl bootout gui/{}/{}", uid(), LABEL))
    }

    /// Whether launchd has the agent loaded — `launchctl print` succeeding is
    /// the same check `status` reports as "loaded". A query that cannot run or
    /// does not answer within [`SUPERVISOR_QUERY_TIMEOUT`] is `None` (unknown).
    pub(super) fn supervisor_is_active() -> Option<bool> {
        let target = format!("gui/{}/{}", uid(), LABEL);
        let out = crate::process::output_with_deadline(
            "launchctl",
            &["print", target.as_str()],
            SUPERVISOR_QUERY_TIMEOUT,
        )?;
        Some(out.status.success())
    }

    /// The binary path the installed launchd agent would start.
    pub(super) fn supervisor_binary_path() -> Option<std::path::PathBuf> {
        parse_supervisor_binary(&plist_path(), parse_program_arguments)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn parse_program_arguments_returns_executable() {
            let plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.cola.bot</string>
    <key>ProgramArguments</key>
    <array>
        <string>/usr/local/bin/cola</string>
        <string>companion</string>
        <string>run</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
</dict>
</plist>
"#;
            assert_eq!(
                parse_program_arguments(plist).as_deref(),
                Some("/usr/local/bin/cola")
            );
            assert!(runs_companion(plist));
        }

        #[test]
        fn parse_program_arguments_missing_key_is_none() {
            assert_eq!(parse_program_arguments("<plist><dict></dict></plist>"), None);
        }

        #[test]
        fn legacy_plist_without_companion_args_is_recognized() {
            let legacy = "<key>ProgramArguments</key><array><string>/usr/local/bin/cola</string></array>";
            assert!(!runs_companion(legacy));
        }

        #[test]
        fn generated_plist_runs_companion_and_snapshots_environment() {
            let plist = plist_content(
                "/Applications/cola & tool/cola",
                "/opt/homebrew/bin:/usr/bin",
                Some("/data/codex"),
            )
            .expect("generated plist");
            assert!(plist.contains("<string>companion</string>"), "{plist}");
            assert!(plist.contains("<string>run</string>"), "{plist}");
            assert!(plist.contains("<key>EnvironmentVariables</key>"), "{plist}");
            assert!(plist.contains("<key>PATH</key>"), "{plist}");
            assert!(
                plist.contains("<string>/opt/homebrew/bin:/usr/bin</string>"),
                "{plist}"
            );
            assert!(plist.contains("<string>/data/codex</string>"), "{plist}");
            assert!(plist.contains("cola &amp; tool"), "{plist}");
            assert!(runs_companion(&plist));
            assert_eq!(
                parse_program_arguments(&plist).as_deref(),
                Some("/Applications/cola & tool/cola")
            );
            assert_eq!(
                parse_plist_environment(&plist, "PATH").as_deref(),
                Some("/opt/homebrew/bin:/usr/bin")
            );
            assert_eq!(
                parse_plist_environment(&plist, "CODEX_HOME").as_deref(),
                Some("/data/codex")
            );
        }

        #[test]
        fn generated_plist_omits_empty_codex_home() {
            let plist = plist_content("/usr/local/bin/cola", "/usr/bin", None).expect("generated plist");
            assert!(!plist.contains("CODEX_HOME"), "{plist}");
            assert_eq!(parse_plist_environment(&plist, "CODEX_HOME"), None);
        }

        #[test]
        fn generated_plist_rejects_line_breaks_in_snapshot_values() {
            for (path, codex_home) in [
                ("/usr/bin", Some("/srv/codex\nnext")),
                ("/usr/bin\nnext", None),
                ("/usr/bin\0bad", None),
            ] {
                let error = plist_content("/usr/bin/cola", path, codex_home)
                    .expect_err("line breaks must not reach the plist");
                assert!(error.to_string().contains("line break"), "{error}");
            }
        }

        #[test]
        fn bootout_targets_only_the_cola_service_not_the_gui_domain() {
            assert_eq!(domain_target("501"), "gui/501");
            assert_eq!(service_target("501"), "gui/501/com.cola.bot");
            assert_eq!(bootout_args("501"), vec!["bootout", "gui/501/com.cola.bot"]);
            assert_eq!(
                bootstrap_args("501", "/Users/u/Library/LaunchAgents/com.cola.bot.plist"),
                vec![
                    "bootstrap",
                    "gui/501",
                    "/Users/u/Library/LaunchAgents/com.cola.bot.plist"
                ]
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Windows: HKCU\...\Run registry value
// ---------------------------------------------------------------------------

#[cfg(any(target_os = "windows", test))]
const WINDOWS_RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(any(target_os = "windows", test))]
const WINDOWS_RUN_VALUE: &str = "cola";

#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct WindowsEnablePlan {
    launcher: std::path::PathBuf,
    is_companion: bool,
    run_data: String,
}

/// Prefer the sibling no-console companion launcher; fall back to cola itself
/// on an install that predates it. Registry REG_SZ data for a path with spaces
/// is double-quoted.
#[cfg(any(target_os = "windows", test))]
fn windows_enable_plan(cola: &std::path::Path, companion_exists: bool) -> WindowsEnablePlan {
    let launcher = if companion_exists {
        cola.with_file_name("cola-companion.exe")
    } else {
        cola.to_path_buf()
    };
    let is_companion = launcher
        .file_name()
        .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case("cola-companion.exe"));
    let run_data = format!("\"{}\"", launcher.display());
    WindowsEnablePlan {
        launcher,
        is_companion,
        run_data,
    }
}

#[cfg(any(target_os = "windows", test))]
fn windows_enable_finish(
    plan: &WindowsEnablePlan,
    register: impl FnOnce(&WindowsEnablePlan) -> anyhow::Result<()>,
    spawn_launcher: impl FnOnce(&std::path::Path) -> anyhow::Result<()>,
    poll_supervisor: impl FnOnce() -> Option<i32>,
) -> anyhow::Result<()> {
    register(plan)?;
    println!(
        "cola autostart enabled: {} at {} -> {}",
        WINDOWS_RUN_VALUE,
        WINDOWS_RUN_KEY,
        plan.launcher.display()
    );
    if plan.is_companion {
        spawn_launcher(&plan.launcher)?;
        match poll_supervisor() {
            Some(pid) => {
                println!("  companion supervisor: running (PID {pid}); will also start at next sign-in")
            }
            None => println!(
                "  companion supervisor: launcher started; will run at next sign-in (check `cola companion status`)"
            ),
        }
    } else {
        println!(
            "  note: cola-companion.exe was not found next to cola.exe; login starts cola directly without crash recovery"
        );
    }
    Ok(())
}

#[cfg(target_os = "windows")]
mod windows {
    use super::*;
    use std::path::PathBuf;

    const RUN_KEY: &str = WINDOWS_RUN_KEY;
    const VALUE: &str = WINDOWS_RUN_VALUE;

    pub(super) fn enable() -> anyhow::Result<()> {
        let exe = PathBuf::from(exe_path()?);
        let companion_exists = exe.with_file_name("cola-companion.exe").is_file();
        let plan = windows_enable_plan(&exe, companion_exists);
        windows_enable_finish(
            &plan,
            register_run_value,
            spawn_hidden_launcher,
            poll_supervisor_after_launch,
        )
    }

    fn reg_command() -> std::process::Command {
        use std::os::windows::process::CommandExt;
        let mut command = std::process::Command::new("reg");
        command.creation_flags(crate::windows_flags::CREATE_NO_WINDOW);
        command
    }

    fn register_run_value(plan: &WindowsEnablePlan) -> anyhow::Result<()> {
        let status = reg_command()
            .arg("add")
            .arg(RUN_KEY)
            .arg("/v")
            .arg(VALUE)
            .arg("/t")
            .arg("REG_SZ")
            .arg("/d")
            .arg(&plan.run_data)
            .arg("/f")
            .status()
            .with_context(|| "cannot run `reg` (Windows registry tool)")?;
        anyhow::ensure!(status.success(), "`reg add` failed with {}", status);
        Ok(())
    }

    fn spawn_hidden_launcher(path: &std::path::Path) -> anyhow::Result<()> {
        crate::windows_process::spawn_detached_hidden(path, &[], path.parent())
            .with_context(|| format!("start companion launcher {}", path.display()))?;
        Ok(())
    }

    fn poll_supervisor_after_launch() -> Option<i32> {
        for _ in 0..20 {
            if let Some(pid) = crate::companion::running_supervisor_pid() {
                return Some(pid);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        crate::companion::running_supervisor_pid()
    }

    pub(super) fn disable() -> anyhow::Result<()> {
        let _ = reg_command()
            .args(["delete", RUN_KEY, "/v", VALUE, "/f"])
            .status();
        println!("cola autostart disabled: {VALUE} at {RUN_KEY}");
        Ok(())
    }

    /// Whether the `Run`-key value exists (the same `reg query` `status` uses).
    /// A query that cannot run or times out is `None` (unknown); an exit status
    /// the registry itself reports is a definite answer.
    pub(super) fn is_registered() -> Option<bool> {
        crate::process::output_with_deadline(
            "reg",
            &["query", RUN_KEY, "/v", VALUE],
            SUPERVISOR_QUERY_TIMEOUT,
        )
        .map(|o| o.status.success())
    }

    /// Whether the companion supervisor is currently running (the Windows
    /// supervisor owns crash recovery, unlike the bare Run value).
    pub(super) fn supervisor_is_active() -> Option<bool> {
        Some(crate::companion::running_supervisor_pid().is_some())
    }

    pub(super) fn status() -> anyhow::Result<()> {
        let out = crate::process::output_with_deadline(
            "reg",
            &["query", RUN_KEY, "/v", VALUE],
            SUPERVISOR_QUERY_TIMEOUT,
        );
        match out {
            Some(o) if o.status.success() => {
                println!("cola autostart: enabled at {RUN_KEY}");
                println!("  {}", String::from_utf8_lossy(&o.stdout).trim());
                match crate::companion::running_supervisor_pid() {
                    Some(pid) => println!("  companion supervisor: running (PID {pid})"),
                    None => println!(
                        "  companion supervisor: not running — run `cola autostart enable` or sign in again"
                    ),
                }
            }
            Some(_) => println!("cola autostart: not installed ({VALUE} absent from {RUN_KEY})"),
            None => println!("cola autostart: could not query `reg query` (timed out)"),
        }
        Ok(())
    }

    /// The binary path the `Run`-key value names — the Windows analogue of the
    /// supervisor's `ExecStart`, so `cola doctor` can flag a stale registration
    /// (a moved binary). The value is written double-quoted (`enable`).
    pub(super) fn supervisor_binary_path() -> Option<PathBuf> {
        let out = crate::process::output_with_deadline(
            "reg",
            &["query", RUN_KEY, "/v", VALUE],
            SUPERVISOR_QUERY_TIMEOUT,
        )?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let value = text
            .lines()
            .find(|line| line.contains("REG_SZ"))
            .and_then(|line| line.split("REG_SZ").nth(1))?
            .trim()
            .trim_matches('"')
            .trim();
        (!value.is_empty()).then(|| PathBuf::from(value))
    }
}

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(target_os = "windows")]
use windows as platform;

fn enable() -> anyhow::Result<()> {
    platform::enable()
}

/// `autostart disable` = stop + unregister (ADR-0039), on every platform. Stop
/// first (the confirmation honors `assume_yes`), then remove the registration;
/// a failed stop still unregisters — removing the registration is the
/// command's primary act — but surfaces as a non-zero exit so scripts see the
/// instance is still up.
///
/// The stop has two halves: the lock-holder stop (with its confirmation), and
/// — for an instance too young to hold the lock, or crash-looping — a direct
/// supervisor stop (ADR-0039 update). A live holder goes through the first
/// half only: it already runs the supervisor itself.
fn disable(assume_yes: bool) -> anyhow::Result<()> {
    disable_with(
        assume_yes,
        crate::stop_supervised_without_holder,
        crate::stop_running_cola,
        crate::companion::stop_runtime,
        platform::disable,
    )
}

fn disable_with(
    assume_yes: bool,
    stop_supervised: impl FnOnce() -> anyhow::Result<bool>,
    stop_running: impl FnOnce(bool) -> anyhow::Result<crate::StopOutcome>,
    stop_companion: impl FnOnce() -> anyhow::Result<()>,
    unregister: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let supervised = stop_supervised();
    let stopped = stop_running(assume_yes);
    // A declined stop leaves cola alive, but the registration still goes away:
    // the companion supervisor must not survive to revive cola after logout or
    // a crash, and Windows has no OS supervisor stop command of its own.
    let companion = match &stopped {
        Ok(crate::StopOutcome::Stopped { .. }) => Ok(()),
        Ok(crate::StopOutcome::Declined) | Ok(crate::StopOutcome::NotRunning) | Err(_) => stop_companion(),
    };
    unregister()?;
    match stopped {
        Ok(crate::StopOutcome::Stopped { pid }) => {
            println!("已停止运行中的 cola (PID {pid})。");
        }
        // The user declined the stop but asked to unregister: honor both halves.
        Ok(crate::StopOutcome::Declined) => {
            println!("保留运行中的 cola 实例（自启动与 companion supervisor 已注销）。");
        }
        Ok(crate::StopOutcome::NotRunning) => {}
        Err(e) => anyhow::bail!("自启动已注销，但停止运行中的 cola 失败：{e}"),
    }
    match supervised {
        Ok(true) => println!("已停止 supervisor 启动的 cola 实例。"),
        Ok(false) => {}
        Err(e) => anyhow::bail!("自启动已注销，但停止 supervisor 启动的 cola 失败：{e}"),
    }
    companion.map_err(|e| anyhow::anyhow!("自启动已注销，但停止 companion supervisor 失败：{e}"))?;
    Ok(())
}

fn status() -> anyhow::Result<()> {
    platform::status()
}
