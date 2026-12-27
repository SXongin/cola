#![cfg_attr(not(test), forbid(unsafe_code))]

mod autostart;
mod backend;
mod bridge;
mod codex;
mod companion;
mod stop;

pub(crate) use stop::{StopOutcome, stop_cli};
mod completions;
mod config;
mod error;
mod feishu;
mod git;
mod logging;
mod opencode;
mod paths;
mod preflight;
mod process;
mod review;
mod setup;
mod state;
mod state_format;
mod state_paths;
mod status;
#[cfg(test)]
mod test_http;
#[cfg(test)]
mod test_ws;
mod update;
mod version;
#[cfg(any(windows, test))]
mod windows_flags;
#[cfg(any(windows, test))]
mod windows_process;

use clap::Parser;
use std::io::IsTerminal;
use std::sync::Arc;
use tracing_subscriber::{EnvFilter, util::SubscriberInitExt};

#[derive(Parser)]
#[command(name = "cola", about = "Bridge bot connecting OpenCode to Feishu")]
struct Cli {
    #[arg(short, long)]
    config: Option<String>,

    /// Log file to append to (default ~/.cola/cola.log, never truncates).
    /// Logs always go to the file; when stdout is a terminal they mirror there
    /// too. Restart won't wipe history since the file is appended, not
    /// overwritten.
    #[arg(short, long)]
    log_file: Option<std::path::PathBuf>,

    /// Take over the singleton lock by terminating any running cola instance,
    /// instead of refusing to start. Set automatically when cola restarts
    /// itself via `/restart`.
    #[arg(long)]
    replace: bool,

    /// Print cola's version and build provenance (release or dev build) and
    /// exit — before config, logging, or the singleton lock (ADR-0027).
    #[arg(short = 'V', long)]
    version: bool,

    /// Internal companion-launch ownership marker (hidden; accepted by every
    /// subcommand so helper identity survives without an inherited env block).
    #[arg(long = "companion-marker", hide = true, global = true)]
    companion_marker: Option<i32>,

    #[command(subcommand)]
    subcommand: Option<Subcommand>,
}

/// Manage cola's boot-time launcher (ADR-0013): install / remove / query it.
#[derive(clap::Subcommand)]
enum Subcommand {
    /// Register cola to start at boot/login, or manage an existing registration.
    Autostart {
        #[command(subcommand)]
        action: autostart::AutostartAction,
    },
    /// Check for and apply a self-update from GitHub Releases (ADR-0015).
    Update {
        /// Only check for an update; download and apply nothing.
        #[arg(long)]
        check: bool,
    },
    /// Stop the running cola instance (Supervisor first, then the lock holder).
    Stop {
        /// Skip the confirmation prompt. A non-TTY run never prompts.
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Restart the running cola instance (Supervisor restart, else a detached
    /// re-exec with the instance's own command line; ADR-0081).
    Restart {
        /// Skip the confirmation prompt. A non-TTY run never prompts.
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Bind the Feishu app to this machine through Device Flow: create a new
    /// app (or update an existing one with only the missing manifest items),
    /// write its credentials into the config, and optionally confirm the
    /// scanning user as the first Host (ADR-0132).
    Setup {
        /// Force the Feishu landing page to offer both creating a new app and
        /// choosing an existing app (Owner/Admin). Interactive runs already
        /// offer both on a first run and ask before replacing an existing
        /// config; this flag skips the question and works without a TTY.
        #[arg(long)]
        choose_app: bool,
        /// Also request the manifest's optional scopes (Instant Reminder) in
        /// any create or update flow. Without it, updates request only
        /// missing required items, and an app missing only optional scopes
        /// reports ready.
        #[arg(long)]
        include_optional: bool,
        /// Emit the readiness and local Agent Client preflight as JSON on
        /// stdout for scripts and the onboarding skill; progress goes to stderr.
        #[arg(long)]
        json: bool,
    },
    /// Reissue the Host Claim on this machine (ADR-0132).
    Claim {
        #[command(subcommand)]
        action: ClaimAction,
    },
    /// Print a one-shot snapshot of the cola installation: run state, autostart,
    /// claim, config/log paths, and the shared OpenCode server (ADR-0081).
    Status {
        /// Emit the same facts as JSON for scripts.
        #[arg(long)]
        json: bool,
    },
    /// Run the environment checks a support request needs (config, Feishu
    /// credentials, OpenCode binary/server, singleton lock, autostart path) and
    /// exit non-zero when a check fails (ADR-0081). For a Codex client it also
    /// reports the daemon, the user's own client and that the configured
    /// provider can complete a real turn within a 60-second budget (ticket
    /// #883).
    Doctor {
        /// Skip the real-turn provider probe. `doctor` runs it by default
        /// because a provider that cannot complete a turn is the failure a
        /// login-shaped check would miss; the probe is bounded at 60 seconds
        /// and starts and deletes a scratch thread on the shared daemon, and it
        /// may incur provider spend, so opt out when that write or spend is
        /// unwanted.
        #[arg(long)]
        no_turn_check: bool,
        /// Deprecated no-op: the turn probe is on by default now. Accepted so
        /// scripts written against the previous release keep working.
        #[arg(long, hide = true)]
        check_turn: bool,
        /// Emit the checks and local Agent Client preflight as JSON on stdout.
        #[arg(long)]
        json: bool,
    },
    /// Print the tail of the log file; `-f` follows it (ADR-0081).
    Logs {
        /// Stream new lines as they are appended (blocks; Ctrl-C to stop).
        #[arg(short = 'f', long)]
        follow: bool,
        /// How many lines to print.
        #[arg(short = 'n', long, default_value_t = 50)]
        lines: usize,
        /// Read a rotated day's file (`cola-YYYY-MM-DD.log`) instead of today's.
        #[arg(long, value_name = "YYYY-MM-DD")]
        date: Option<String>,
    },
    /// Inspect the config file: its resolved path, effective values, or validity
    /// (ADR-0081).
    Config {
        #[command(subcommand)]
        action: config::ConfigAction,
    },
    /// Supervise the shared Codex Desktop setup on this machine (#1048).
    Companion {
        #[command(subcommand)]
        action: companion::CompanionAction,
    },
    /// Print a shell completion script to stdout, or install it into the
    /// shell's completion directory with `--install`.
    Completions {
        /// The shell to generate completions for. Optional with `--install`,
        /// which infers it from `$SHELL` when omitted.
        #[arg(value_enum, required_unless_present = "install")]
        shell: Option<clap_complete::Shell>,
        /// Write the script into the shell's user completion directory instead
        /// of printing it.
        #[arg(long)]
        install: bool,
        /// With `--install`, report the target path and write nothing.
        #[arg(long, requires = "install")]
        dry_run: bool,
    },
    /// Print cola's version and build provenance (same as `--version`).
    Version,
}

/// Machine-local Host Claim administration (ADR-0132).
#[derive(clap::Subcommand)]
enum ClaimAction {
    /// Return the Access List to unclaimed and make a fresh Claim Code
    /// available. A running instance is restarted through `cola restart` so it
    /// starts unclaimed and prints the new code; otherwise the next start does.
    Reset {
        /// Skip the confirmation prompt. A non-TTY run never prompts.
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

/// The default append log file, used when `--log-file` is not given.
fn default_log_path() -> std::path::PathBuf {
    state::StateLayout::default().log()
}

/// Resolve the config file, walking the fallback chain and giving a first-use
/// hint when none is found.
///
/// `--config` is used verbatim; otherwise `./cola.toml` then `~/.cola/cola.toml`
/// are tried. If nothing exists, prints a first-run guide (Feishu credentials
/// are mandatory, so silently running on defaults is pointless) and exits
/// non-zero.
fn resolve_config_or_exit(explicit: &Option<String>) -> std::path::PathBuf {
    let home = dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
    match config::resolve_path_from_env(explicit.as_deref()) {
        Some(path) => path,
        None => {
            let home_cfg = state::StateLayout::for_home(&home).config_file();
            eprintln!(
                "首次使用 cola：未找到配置文件（已依次查找 `./cola.toml`、`{}`）。\n\
                 请从仓库中的 `cola.toml.example` 复制并填写飞书 app_id / app_secret：\n\
                 \x20 cp cola.toml.example cola.toml   # 然后编辑 cola.toml\n\
                 \x20 mkdir -p ~/.cola && cp cola.toml.example ~/.cola/cola.toml   # 或放到统一状态目录",
                home_cfg.display()
            );
            std::process::exit(1);
        }
    }
}

/// The active Agent Client this build can actually construct (ADR-0090 §5).
///
/// Both known kinds have a `Backend` in this build: OpenCode's is the legacy
/// adapter, Codex's landed with ticket #879 (thread discovery, the adapter-owned
/// subscription and the neutral read model). The gate stays explicit — a future
/// `kind` with no adapter must be refused here rather than booting with the
/// legacy OpenCode settings the config did not ask for. Resolution itself stays
/// pure and `cola config validate` still calls such a config valid.
fn require_supported_client(active: &config::ActiveClient) -> anyhow::Result<()> {
    match active.kind {
        config::ClientKind::Opencode | config::ClientKind::Codex => Ok(()),
    }
}

/// Attach at boot through the active client's lifecycle (spec #860, ticket
/// #875).
///
/// The client owns discovery, the generation probe and the optional start; the
/// daemon supplies only the policy-derived spawn allowance. `eager` is the one
/// boot mode that may spawn; `auto` and `never` attach if a server exists and
/// otherwise stay serverless (Lazy Start is the demand path). An inconclusive
/// generation probe is not fatal at boot: cola starts serverless and the
/// reconnect loop attaches once the probe classifies.
async fn attach_at_boot(client: &dyn backend::Backend, allow_spawn: bool) -> anyhow::Result<String> {
    // Boot has no turn to protect: the daemon has not started serving yet.
    let never_busy = || false;
    let request = backend::EnsureAttached {
        allow_spawn,
        heal_when_busy: false,
        busy: &never_busy,
        boot: true,
    };
    match backend::ServerLifecycle::ensure_attached(client, request).await {
        Ok(backend::AttachOutcome::Attached) => Ok(client.base_url()),
        Ok(backend::AttachOutcome::Serverless) => Ok(String::new()),
        Ok(backend::AttachOutcome::Inconclusive { url, evidence }) => {
            tracing::warn!("generation probe inconclusive at {url}; staying serverless: {evidence}");
            Ok(String::new())
        }
        Err(e) => Err(e.into()),
    }
}

/// Path of the singleton lock file — created atomically at startup so a second
/// cola process refuses to start and stays out of the Feishu WS + permission
/// flow (two instances double-answer permission cards and double-send events).
fn lock_file_path() -> std::path::PathBuf {
    state::StateLayout::default().lock()
}

/// Hold the singleton lock for the lifetime of the process. Fails fast if
/// another cola is already running (its PID is in the lock file). The lock file
/// is cleaned up on drop.
struct SingletonLock(std::path::PathBuf);

/// Outcome of trying to take the singleton lock.
enum AcquireOutcome {
    /// This process now holds the lock.
    Acquired(SingletonLock),
    /// A live cola instance holds the lock (owner PID reported).
    HeldByInstance { pid: i32 },
}

/// The identity fields the singleton-lock checks compare.
type ProcessIdentity = (Option<std::path::PathBuf>, Option<String>);

/// A snapshot of one process's identity via sysinfo: its executable path and
/// its argv[0] (None if the PID is not visible). Shared by the two identity
/// checks below so the refresh shape — the sysinfo call that must run before
/// `exe()`/`cmd()` are populated — lives in exactly one place.
///
/// `Err` means the process table could not be built, which is *not* the same as
/// a PID that is not in a table that was built: callers gating a destructive
/// action must treat it as "cannot verify" rather than "not there".
fn process_identity(pid: i32) -> Result<Option<ProcessIdentity>, sysinfo::Error> {
    let mut system = sysinfo::System::new()?;
    system.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::Some(&[sysinfo::Pid::from_u32(pid as u32)]),
        false,
        sysinfo::ProcessRefreshKind::nothing()
            .with_exe(sysinfo::UpdateKind::Always)
            .with_cmd(sysinfo::UpdateKind::Always),
    );
    Ok(system.process(sysinfo::Pid::from_u32(pid as u32)).map(|proc_| {
        (
            proc_.exe().map(|p| p.to_path_buf()),
            proc_.cmd().first().map(|s| s.to_string_lossy().into_owned()),
        )
    }))
}

/// Whether a PID refers to a live process whose executable is named cola.
/// Guards the takeover path: never kill a PID that reuse has handed to an
/// unrelated program (the lock file may carry a stale PID). Uses the
/// executable name first (registered by the OS, not spoofable via argv), with
/// the command-line argv as a fallback.
pub(crate) fn is_cola_process(pid: i32) -> bool {
    let Ok(Some((exe, argv0))) = process_identity(pid) else {
        return false;
    };
    if exe.as_ref().is_some_and(|e| e.to_string_lossy().contains("cola")) {
        return true;
    }
    if argv0.is_some_and(|a| a.contains("cola")) {
        return true;
    }
    exe.as_deref().is_some_and(executable_matches_own_binary)
}

/// A copied/renamed cola binary (`assistant`, for example) has neither "cola"
/// in its executable path nor argv0, so compare its bytes with the running
/// CLI's own executable as the fallback identity.
fn executable_matches_own_binary(exe: &std::path::Path) -> bool {
    use std::io::Read;
    let Ok(current) = std::env::current_exe() else {
        return false;
    };
    if exe == current {
        return true;
    }
    if let (Ok(left), Ok(right)) = (std::fs::canonicalize(exe), std::fs::canonicalize(&current))
        && left == right
    {
        return true;
    }
    let (Ok(left_meta), Ok(right_meta)) = (std::fs::metadata(exe), std::fs::metadata(&current)) else {
        return false;
    };
    if left_meta.len() != right_meta.len() {
        return false;
    }
    let (Ok(mut left), Ok(mut right)) = (std::fs::File::open(exe), std::fs::File::open(&current)) else {
        return false;
    };
    let mut left_buf = [0u8; 8192];
    let mut right_buf = [0u8; 8192];
    loop {
        let (left_n, right_n) = match (left.read(&mut left_buf), right.read(&mut right_buf)) {
            (Ok(left_n), Ok(right_n)) => (left_n, right_n),
            _ => return false,
        };
        if left_n != right_n || left_buf[..left_n] != right_buf[..right_n] {
            return false;
        }
        if left_n == 0 {
            return true;
        }
    }
}

/// Whether `pid` owns the singleton lock under its own HOME's state dir. This
/// finds a daemon even when its executable was copied under another name.
fn process_holds_cola_lock(pid: i32) -> bool {
    let Some(environ) = process::environ(pid) else {
        return false;
    };
    let Some(home) = home_from_environ(&environ).or_else(dirs::home_dir) else {
        return false;
    };
    let lock = state::StateLayout::for_home(&home).lock();
    std::fs::read_to_string(lock)
        .ok()
        .and_then(|raw| raw.trim().parse::<i32>().ok())
        == Some(pid)
}

/// Whether a PID refers to a live process. A zombie ('Z') is treated as DEAD:
/// it can no longer handle a permission or post an event, so a lock owned by
/// one is stale and reclaimable. This is what lets a `/restart` child start
/// while the old process lingers as a zombie until its parent (the interactive
/// shell) reaps it — without this, the child sees the old PID, refuses to start
/// ("Another cola instance"), and exits, leaving nothing running.
///
/// Cross-platform via sysinfo: a missing process is dead; an existing process
/// whose zombie state cannot be determined is treated as alive (conservative —
/// never steal a lock we can't verify is dead).
fn pid_alive(pid: i32) -> bool {
    process::alive(pid)
}

/// Whether a lock owner is still capable of processing events: a live
/// (non-zombie) process whose identity is still readable. A process whose
/// cmdline/exe have vanished has had its memory map torn down by the kernel
/// (`exit_mm` inside `do_exit`) but is not yet marked a zombie — it is
/// mid-exit and dying, so it must not block a `/restart` (the replacement
/// would see "alive but not a cola process" and refuse to replace it, leaving
/// nothing running — the exit-window bug, ADR-0021). "Alive" for the
/// singleton means "can still answer a permission or post an event", which a
/// dying process cannot.
fn owner_functionally_alive(pid: i32) -> bool {
    pid_alive(pid) && identity_readable(pid)
}

/// Whether a process's identity (`/proc/<pid>/exe` or cmdline) is still
/// readable. Unreadable means the kernel has already torn down the process's
/// memory map: it is inside `do_exit`, alive per its status but unable to do
/// anything further. A process table that cannot be built proves none of that,
/// so it counts as readable: the owner is never declared stale on a failed
/// read (ADR-0005, "alive-but-unverifiable = alive").
fn identity_readable(pid: i32) -> bool {
    identity_readable_in(process_identity(pid))
}

/// The decision [`identity_readable`] makes from one identity read, split out
/// so the fallback is testable: on Linux the table construction never fails.
fn identity_readable_in(read: Result<Option<ProcessIdentity>, sysinfo::Error>) -> bool {
    match read {
        Ok(Some((exe, argv0))) => exe.is_some() || argv0.is_some(),
        Ok(None) => false,
        Err(_) => true,
    }
}

impl SingletonLock {
    fn acquire() -> anyhow::Result<AcquireOutcome> {
        Self::acquire_at(lock_file_path())
    }

    /// Try to take the singleton lock at `path`. A lock file whose PID is no
    /// longer a live cola is a stale leftover from a crashed/killed process and
    /// is reclaimed instead of failing forever. An owner that is dead, a
    /// zombie, or mid-`exit()` counts as stale (see [`owner_functionally_alive`]),
    /// which is what lets a `/restart` child start while the old process
    /// lingers as a zombie or exits. A LIVE owner that can still process
    /// events is reported so the caller can decide whether to replace it.
    fn acquire_at(path: std::path::PathBuf) -> anyhow::Result<AcquireOutcome> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        loop {
            if let Some(pid) = stale_lock_owner(&path) {
                tracing::warn!("Removing stale singleton lock (owner PID {} is not alive)", pid);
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
                    tracing::info!("Acquired singleton lock at {}", path.display());
                    return Ok(AcquireOutcome::Acquired(SingletonLock(path)));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let owner = std::fs::read_to_string(&path).unwrap_or_default();
                    match owner.trim().parse::<i32>() {
                        // A live owner that can still process events is a
                        // genuine conflict.
                        Ok(pid) if owner_functionally_alive(pid) => {
                            return Ok(AcquireOutcome::HeldByInstance { pid });
                        }
                        // Owner died, turned zombie, or is mid-exit between the
                        // stale check and the open; loop to reclaim it and retry.
                        Ok(_) => {}
                        // Content that is not a PID: no owner to verify. Removing
                        // it here would race a concurrent starter — both read the
                        // same bogus content, one removes-and-creates a valid
                        // lock, the other then removes THAT and creates its own,
                        // and two colas hold the lock. Fail closed instead (the
                        // lock's existence is the mutex; the PID is only
                        // advisory), and let the operator clear it — `cola doctor`
                        // reports it as a failure.
                        Err(_) => {
                            anyhow::bail!(
                                "单例锁文件内容无法解析（{}）—— 为避免两个实例同时运行，\
                                 拒绝启动。确认没有 cola 在运行后删除该文件再启动。",
                                path.display()
                            )
                        }
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
}

/// Terminate the running cola instance (SIGTERM, escalating to SIGKILL on unix;
/// `taskkill /F` on Windows) and wait for it to die. Only ever kills a PID
/// verified to be a live cola process — a stale lock file may hold a PID that
/// reuse has handed to an unrelated program, which must never be killed.
///
/// An owner that is already dead, a zombie, or mid-`exit()` is NOT an error: a
/// `/restart` parent exits via `std::process::exit` (no Drop) right after
/// spawning its replacement, so its PID can tip from "alive" (as the lock check
/// saw it) to mid-exit to zombie by the time we get here. Mid-exit a process
/// has no readable `/proc/exe` or cmdline, so `is_cola_process` reports false
/// and refusing here would kill every restart with nothing left running.
/// Nothing is alive to kill; the caller's re-acquire reclaims the now-stale
/// lock (mid-exit and zombie both count as stale in `stale_lock_owner`). Only
/// an owner that is STILL ALIVE and capable of processing yet not a cola
/// process is the PID-reuse danger this guard exists to refuse.
fn replace_instance(pid: i32) -> anyhow::Result<()> {
    if !owner_functionally_alive(pid) {
        tracing::warn!("lock owner PID {} is dead or exiting; nothing to replace", pid);
        return Ok(());
    }
    if !is_cola_process(pid) {
        anyhow::bail!(
            "lock owner PID {} is not a cola process; refusing to kill it \
             (stale PID reused by another program?)",
            pid
        );
    }
    process::terminate(pid)?;
    for _ in 0..50 {
        if !pid_alive(pid) {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    tracing::warn!("PID {} did not exit on SIGTERM; sending SIGKILL", pid);
    process::force_kill(pid)?;
    for _ in 0..50 {
        if !pid_alive(pid) {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    anyhow::bail!("old cola instance PID {} did not exit after SIGKILL", pid)
}

/// Prompt on the terminal with a `[y/N]` question and parse the answer. Shared
/// by the takeover and stop confirmations so the read/parse convention cannot
/// drift between them.
fn confirm(prompt: &str) -> anyhow::Result<bool> {
    confirm_on(prompt, &mut std::io::stdout())
}

fn confirm_on(prompt: &str, output: &mut dyn std::io::Write) -> anyhow::Result<bool> {
    let stdin = std::io::stdin();
    confirm_from(prompt, output, &mut stdin.lock())
}

/// Flush a `[y/N]` prompt to `output` before blocking on one answer line from
/// `input`, so callers can keep stdout parseable in JSON mode.
pub(crate) fn confirm_from(
    prompt: &str,
    output: &mut dyn std::io::Write,
    input: &mut dyn std::io::BufRead,
) -> anyhow::Result<bool> {
    write!(output, "{prompt}")?;
    output.flush()?;
    let mut line = String::new();
    input.read_line(&mut line)?;
    Ok(parse_confirm(&line))
}

/// Ask the user (on a terminal) whether to replace the running instance.
/// Returns whether they agreed. Non-interactive startup never prompts: it uses
/// `--replace` or fails fast.
fn confirm_replace(pid: i32) -> anyhow::Result<bool> {
    confirm(&format!(
        "⚠️ 另一个 cola 实例（PID {pid}）正在运行。是否替换它并接管？[y/N] "
    ))
}

/// Ask the user (on a terminal) whether to stop the running instance; the
/// prompt names the cost — a running turn's card is truncated (ADR-0039).
fn confirm_stop(pid: i32) -> anyhow::Result<bool> {
    confirm(&format!(
        "⚠️ 停止运行中的 cola (PID {pid})？正在进行的对话会被截断。[y/N] "
    ))
}

/// Whether a user-typed answer to a `[y/N]` prompt means yes. Accepts y/yes,
/// case-insensitively; anything else (including empty/Enter) is no.
fn parse_confirm(line: &str) -> bool {
    matches!(line.trim().to_lowercase().as_str(), "y" | "yes")
}

/// Whether the PID recorded in a lock file is stale and the lock can be
/// reclaimed. `None` means "not reclaimable" — either the file can't be read,
/// the PID can't be parsed, or the owner is genuinely alive and capable of
/// processing events (see [`owner_functionally_alive`]). An owner that is
/// dead, a zombie, OR mid-`exit()` (alive per its status but identity already
/// torn down) is stale: in each case it can no longer process events.
fn stale_lock_owner(path: &std::path::Path) -> Option<i32> {
    let owner = std::fs::read_to_string(path).ok()?;
    let pid = owner.trim().parse::<i32>().ok()?;
    if owner_functionally_alive(pid) {
        None
    } else {
        Some(pid)
    }
}

/// The PID of a live cola daemon holding the singleton lock, if any. Used by
/// `cola update` to decide whether to talk about "restart" (a daemon is
/// running) or "start" (nothing is running) after replacing the binary, and by
/// `update::restart_cli` to verify a supervisor restart actually took effect.
pub(crate) fn running_daemon_pid() -> Option<i32> {
    running_daemon_pid_at(&lock_file_path())
}

/// Find the running daemon that owns `config_path`, even when it was started
/// with a different HOME and therefore uses a singleton lock in that HOME's
/// `~/.cola`.
fn running_daemon_pid_for_config(config_path: &std::path::Path) -> Option<i32> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let target = normalize_config_path(config_path, &cwd);
    let fallback_home = dirs::home_dir();
    let self_pid = std::process::id() as i32;
    let candidates: Vec<i32> = process::pids()
        .into_iter()
        .filter(|pid| *pid != self_pid)
        .collect();
    select_matching_daemon(
        running_daemon_pid(),
        |pid| daemon_process_matches_config(pid, &target, &cwd, fallback_home.as_deref()),
        candidates,
    )
}

/// Choose the daemon that actually owns `target`'s config: a lock holder is
/// used when it matches or cannot be classified, otherwise scan candidates for
/// a daemon started under another HOME with the same explicit config.
fn select_matching_daemon(
    lock_pid: Option<i32>,
    mut matches: impl FnMut(i32) -> Option<bool>,
    candidates: impl IntoIterator<Item = i32>,
) -> Option<i32> {
    if let Some(pid) = lock_pid {
        match matches(pid) {
            Some(false) => {}
            _ => return Some(pid),
        }
    }
    candidates.into_iter().find(|pid| matches(*pid) == Some(true))
}

fn daemon_process_matches_config(
    pid: i32,
    target: &std::path::Path,
    cwd: &std::path::Path,
    fallback_home: Option<&std::path::Path>,
) -> Option<bool> {
    let argv = process::cmd(pid)?;
    if argv_subcommand(&argv).is_some() {
        return Some(false);
    }
    let daemon_cwd = process::cwd(pid)?;
    let environ = process::environ(pid);
    let daemon_config = daemon_config_path(
        pid,
        Some(&argv),
        Some(&daemon_cwd),
        environ.as_deref(),
        fallback_home,
    )
    .ok()?;
    if normalize_config_path(&daemon_config, cwd) != target {
        return Some(false);
    }
    Some(is_cola_process(pid) || process_holds_cola_lock(pid))
}

/// The first positional token (a subcommand) after the global options, if any.
fn argv_subcommand(argv: &[String]) -> Option<&str> {
    let mut index = 1;
    while index < argv.len() {
        let arg = &argv[index];
        if arg == "--" {
            return argv.get(index + 1).map(String::as_str);
        }
        if matches!(
            arg.as_str(),
            "--config" | "-c" | "--log-file" | "-l" | "--companion-marker"
        ) {
            index += 2;
            continue;
        }
        if arg.starts_with("--config=")
            || (arg.starts_with("-c") && arg.len() > 2)
            || arg.starts_with("--log-file=")
            || arg.starts_with("--companion-marker=")
            || (arg.starts_with("-l") && arg.len() > 2)
            || arg.starts_with('-')
        {
            index += 1;
            continue;
        }
        return Some(arg.as_str());
    }
    None
}

/// [`running_daemon_pid`] against an explicit lock path, so the stop decision
/// can be tested without touching the real `~/.cola/cola.lock`.
fn running_daemon_pid_at(lock_path: &std::path::Path) -> Option<i32> {
    let raw = std::fs::read_to_string(lock_path).ok()?;
    let pid = raw.trim().parse::<i32>().ok()?;
    (pid_alive(pid) && is_cola_process(pid)).then_some(pid)
}

/// The stop decision, injectable for tests (ADR-0039): `confirm` carries the
/// interactive answer (`None` = no prompt — non-TTY or `--yes`), `supervisor`
/// the platform stop command when an Autostart artifact is installed.
pub(crate) fn stop_running_cola_at(
    lock_path: &std::path::Path,
    confirm: Option<bool>,
    supervisor: Option<&str>,
) -> anyhow::Result<StopOutcome> {
    let Some(pid) = running_daemon_pid_at(lock_path) else {
        return Ok(StopOutcome::NotRunning);
    };
    if confirm == Some(false) {
        return Ok(StopOutcome::Declined);
    }
    // Supervisor first (ADR-0039): a launchd agent with `KeepAlive` would
    // respawn a directly-killed process, so the stop must go through it. A
    // failing supervisor command is not fatal — the PID path below is the
    // fallback.
    if let Some(cmd) = supervisor
        && let Err(e) = run_supervisor_command(cmd)
    {
        tracing::warn!("supervisor stop failed ({e}); falling back to PID {pid}");
    }
    // The supervisor may have terminated the Singleton Lock holder already;
    // skip the signal path then (an already-dead owner makes `replace_instance`
    // a noisy no-op).
    if owner_functionally_alive(pid) {
        replace_instance(pid)?;
    }
    Ok(StopOutcome::Stopped { pid })
}

/// How long a Supervisor command may run before it is killed. `systemctl
/// --user`/`launchctl` can stall on a wedged user manager; a bounded wait keeps
/// `cola restart`/`stop` responsive (the bounded PID check that follows would
/// otherwise never start).
const SUPERVISOR_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Run a Supervisor command (`systemctl --user stop|restart ...` /
/// `launchctl bootout|kickstart ...`) through `sh -c`, so a failure is a value
/// the caller can fall back from instead of a hard error (ADR-0039). Bounded by
/// [`SUPERVISOR_TIMEOUT`]: a stalled command is killed and reported as a
/// failure.
fn run_supervisor_command(cmd: &str) -> anyhow::Result<()> {
    let mut child = std::process::Command::new("sh")
        .args(["-c", cmd])
        .spawn()
        .map_err(|e| anyhow::anyhow!("cannot run `{cmd}`: {e}"))?;
    let deadline = std::time::Instant::now() + SUPERVISOR_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait()? {
            anyhow::ensure!(status.success(), "`{cmd}` exited with {status}");
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("`{cmd}` 超时（{}s）", SUPERVISOR_TIMEOUT.as_secs());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Stop the running cola instance (ADR-0039). On an interactive terminal the
/// user confirms first unless `assume_yes`; a non-TTY run never prompts, so
/// scripts are not blocked. The Supervisor (if registered) goes first; the
/// Singleton Lock holder is terminated by PID afterwards. With no live lock
/// holder this is a strict no-op — stopping a starting supervisor is the
/// separate `autostart disable` path.
pub(crate) fn stop_running_cola(assume_yes: bool) -> anyhow::Result<StopOutcome> {
    let lock = lock_file_path();
    let observed = running_daemon_pid_at(&lock);
    let confirm = observed
        .filter(|_| !assume_yes && std::io::stdin().is_terminal())
        .map(confirm_stop)
        .transpose()?;
    stop::stop_running_cola_with(
        &lock,
        observed,
        confirm,
        crate::companion::stop_runtime,
        autostart::supervisor_stop_command().as_deref(),
    )
}

/// The stop half of `autostart disable` that [`stop_running_cola`] cannot
/// reach: a registered unit may be activating — the Singleton Lock is taken
/// only after config/log setup — or crash-looping, so no lock holder exists
/// and [`stop_running_cola`] reports 未运行 without ever consulting the
/// Supervisor. `cola stop` stays scoped to the lock holder (ADR-0039).
/// Returns whether an active unit was asked to stop.
pub(crate) fn stop_supervised_without_holder() -> anyhow::Result<bool> {
    let Some(cmd) = autostart::supervisor_stop_command() else {
        return Ok(false); // no registration: nothing to stop outside the lock
    };
    stop_supervised_without_holder_at(
        &lock_file_path(),
        Some(&cmd),
        // ADR-0039 bounds this stop by the supervisor's own state — an
        // inactive or unloaded unit is never poked. An unknown answer is not
        // "active", so it does not widen that scope.
        autostart::supervisor_is_active() == Some(true),
    )
}

/// [`stop_supervised_without_holder`] with the lock path, supervisor command,
/// and unit state injected for tests. `supervisor = None` means no
/// registration; `active = false` means an inactive unit (no stop to run).
fn stop_supervised_without_holder_at(
    lock_path: &std::path::Path,
    supervisor: Option<&str>,
    active: bool,
) -> anyhow::Result<bool> {
    if running_daemon_pid_at(lock_path).is_some() {
        // A live holder belongs to `stop_running_cola_at`, which already runs
        // the Supervisor (and honors a decline) — don't stop it twice.
        return Ok(false);
    }
    let Some(cmd) = supervisor else {
        return Ok(false);
    };
    if !active {
        return Ok(false);
    }
    run_supervisor_command(cmd)?;
    Ok(true)
}

/// The running instance's restart-relevant identity, read once from the OS
/// before any restart attempt. Extracted so the supervisor-vs-direct decision is
/// testable without a live daemon (issue #718).
struct RestartTarget {
    /// The instance's own command line — the only record of how it started.
    argv: Option<Vec<String>>,
    /// Its executable, when the process table reports it.
    exe: Option<std::path::PathBuf>,
    /// Its working directory, so a relative `--config`/`./cola.toml` resolves.
    cwd: Option<std::path::PathBuf>,
    /// A registered supervisor's restart command, if any.
    supervisor_command: Option<String>,
    /// Whether that supervisor started `pid` (ADR-0021).
    supervisor_owns: bool,
}

/// What `cola restart` will do with the instance.
enum RestartPlan {
    /// Restart the unit: the supervisor brings the daemon back itself.
    Supervisor(String),
    /// Re-exec the instance directly with a detached replacement.
    Direct(DirectRestart),
}

/// The direct path's spawn inputs.
struct DirectRestart {
    program: String,
    argv: Vec<String>,
    cwd: Option<std::path::PathBuf>,
    /// The daemon's own home when it differs from the CLI's environment.
    home: Option<std::path::PathBuf>,
}

/// The running instance's identity read once from the OS plus its preflighted
/// restart plan. Keeping preflight separate from execution lets a caller like
/// `claim reset` refuse before mutating the Access List.
struct PreparedRestart {
    pid: i32,
    plan: RestartPlan,
    /// The direct fallback if the Supervisor command fails, preflighted too.
    direct_fallback: Option<DirectRestart>,
}

impl PreparedRestart {
    fn with_daemon_home(mut self, home: Option<&std::path::Path>) -> Self {
        let home = home.map(std::path::Path::to_path_buf);
        if let RestartPlan::Direct(direct) = &mut self.plan {
            direct.home = home.clone();
        }
        if let Some(direct) = &mut self.direct_fallback {
            direct.home = home;
        }
        self
    }
}

fn read_restart_target(pid: i32) -> RestartTarget {
    RestartTarget {
        argv: process::cmd(pid),
        exe: process::exe(pid),
        cwd: process::cwd(pid),
        supervisor_command: autostart::supervisor_restart_command(),
        supervisor_owns: autostart::supervisor_owns(pid),
    }
}

fn prepare_restart(pid: i32) -> anyhow::Result<PreparedRestart> {
    prepare_restart_for(pid, read_restart_target(pid))
}

fn prepare_restart_for(pid: i32, target: RestartTarget) -> anyhow::Result<PreparedRestart> {
    match plan_restart(&target)? {
        RestartPlan::Direct(direct) => Ok(PreparedRestart {
            pid,
            plan: RestartPlan::Direct(direct),
            direct_fallback: None,
        }),
        RestartPlan::Supervisor(cmd) => Ok(PreparedRestart {
            pid,
            plan: RestartPlan::Supervisor(cmd),
            direct_fallback: plan_direct(&target).ok(),
        }),
    }
}

/// Choose the restart path from the instance's identity: the supervisor only
/// when it both exists and OWNS the running process (ADR-0021) — restarting the
/// unit while an unrelated manual instance holds the lock starts a process that
/// cannot acquire it, which `Restart=on-failure` then crash-loops.
fn plan_restart(target: &RestartTarget) -> anyhow::Result<RestartPlan> {
    if target.supervisor_owns
        && let Some(cmd) = &target.supervisor_command
    {
        return Ok(RestartPlan::Supervisor(cmd.clone()));
    }
    Ok(RestartPlan::Direct(plan_direct(target)?))
}

/// The direct re-exec: the INSTANCE's own argv, its live executable when the
/// process table reports one (argv[0] may be relative or stale), and its working
/// directory. `--replace` is appended at spawn ([`restart_args`]) so the
/// successor takes the lock from the instance being replaced.
fn plan_direct(target: &RestartTarget) -> anyhow::Result<DirectRestart> {
    let Some(argv) = &target.argv else {
        anyhow::bail!("无法读取运行中 cola 的启动参数；请先 `cola stop` 再手动启动。");
    };
    let Some((argv0, args)) = argv.split_first() else {
        anyhow::bail!("运行中 cola 的启动参数为空");
    };
    // Prefer the process's own executable path, resolved through
    // `live_exe_path`: it strips Linux's "/path/cola (deleted)" a replaced
    // binary renders as and checks a file actually exists there (issue #551),
    // which also protects the spawn from a phantom path. Fall back to argv[0]
    // only when it is a real file or a bare name on PATH; otherwise refuse
    // BEFORE touching the running instance, so a failed restart never leaves
    // cola down.
    let program = target
        .exe
        .as_deref()
        .and_then(crate::update::live_exe_path)
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| !p.is_empty())
        .filter(|p| spawnable(p))
        .unwrap_or_else(|| argv0.clone());
    if !spawnable(&program) {
        anyhow::bail!("无法定位运行中 cola 的可执行文件（{program}）；请先 `cola stop` 再手动启动。");
    }
    Ok(DirectRestart {
        program,
        argv: args.to_vec(),
        cwd: target.cwd.clone(),
        home: None,
    })
}

/// `cola restart` (ADR-0081). A registered Supervisor restarts the unit
/// (`systemctl --user restart` / `launchctl kickstart -k`), which also brings it
/// back up. Without one, the lock holder is terminated and a detached
/// replacement is spawned from the instance's OWN command line (the CLI has no
/// startup args of its own to reuse) plus `--replace`. The replacement's stdio
/// is null — logs already go to the log file.
fn restart_cli(assume_yes: bool) -> anyhow::Result<()> {
    let Some(pid) = running_daemon_pid() else {
        println!("cola 未运行。");
        return Ok(());
    };
    if !assume_yes
        && std::io::stdin().is_terminal()
        && !confirm(&format!(
            "⚠️ 重启运行中的 cola (PID {pid})？正在进行的对话会被截断。[y/N] "
        ))?
    {
        println!("已取消。");
        return Ok(());
    }
    // Preflight the identity and plan BEFORE stopping anything: without a
    // supervisor its command line, executable and working directory are the
    // only record of how it was started.
    execute_prepared_restart(prepare_restart(pid)?)
}

/// Execute a preflighted restart. A failing Supervisor command falls back to
/// the preflighted direct plan instead of leaving cola down.
fn execute_prepared_restart(prepared: PreparedRestart) -> anyhow::Result<()> {
    let pid = prepared.pid;
    match prepared.plan {
        RestartPlan::Direct(direct) => finish_direct_restart(pid, direct),
        RestartPlan::Supervisor(cmd) => {
            if run_supervisor_command(&cmd).is_ok() {
                return report_restart(wait_for_new_daemon(Some(pid)));
            }
            let direct = prepared.direct_fallback.ok_or_else(|| {
                anyhow::anyhow!(
                    "supervisor 重启失败，且无法直接重启运行中的 cola；请先 `cola stop` 再手动启动。"
                )
            })?;
            finish_direct_restart(pid, direct)
        }
    }
}

/// Spawn the direct replacement and wait for it to take the lock.
fn finish_direct_restart(pid: i32, direct: DirectRestart) -> anyhow::Result<()> {
    // Spawn FIRST with `--replace`: the successor takes the lock by terminating
    // the old holder itself (the same takeover `/restart` uses), so there is no
    // window where cola is down. Re-exec in the instance's own working directory
    // so a relative `--config`/`./cola.toml` resolves as before.
    spawn_detached(
        &direct.program,
        &direct.argv,
        direct.cwd.as_deref(),
        direct.home.as_deref(),
    )?;
    report_restart(wait_for_new_daemon(Some(pid)))
}

/// Print the restart outcome; verification is what keeps the CLI honest — a
/// supervisor restart reports success even when the new instance never took the
/// lock, so an unconfirmed restart is a non-zero exit (ADR-0081), letting a
/// script notice.
fn report_restart(confirmed: bool) -> anyhow::Result<()> {
    if confirmed {
        println!("cola 已重启。");
        Ok(())
    } else {
        anyhow::bail!("重启已请求，但未确认新实例接管单例锁；请用 `cola status` 查看。")
    }
}

/// Result of one `cola claim reset` attempt. Kept separate from the CLI so the
/// running/not-running branch is testable without a live daemon.
#[derive(Debug, PartialEq, Eq)]
struct ClaimResetOutcome {
    cleared: bool,
    restarted: bool,
}

/// `cola claim reset` (ADR-0132): clear the Host from the Access List and, when
/// a daemon holds the lock, restart it through the existing restart mechanism
/// so the replacement starts unclaimed and prints a fresh Claim Code. Without a
/// running daemon the next normal start prints it. The running instance's
/// config match and restart viability are preflighted BEFORE the Access List is
/// touched. A relative `access_file` is already anchored at the config file's
/// directory by [`config::load`] / [`config::resolve_access_file_path`], so no
/// process cwd is consulted. If the restart fails AFTER the disk reset, the old
/// daemon is terminated so it cannot keep serving the old in-memory Host
/// against an unclaimed disk. A daemon that appears concurrently with the reset
/// is observed after the write and restarted or stopped, closing the startup
/// race.
fn claim_reset_at<P>(
    configured_access_path: &std::path::Path,
    mut observe_running: impl FnMut() -> Option<i32>,
    prepare: impl FnOnce(i32) -> anyhow::Result<(std::path::PathBuf, P)>,
    restart: impl FnOnce(P) -> anyhow::Result<()>,
    stop_old: impl FnOnce(i32) -> anyhow::Result<()>,
) -> anyhow::Result<ClaimResetOutcome> {
    if let Some(pid) = observe_running() {
        let (access_path, plan) = prepare(pid)?;
        let (cleared, _guard) = reset_access_list(&access_path)?;
        return match restart(plan) {
            Ok(()) => Ok(ClaimResetOutcome {
                cleared,
                restarted: true,
            }),
            Err(error) => Err(stop_after_reset_failure(pid, "重启失败", &error, stop_old(pid))),
        };
    }

    let (cleared, _initial_guard) = reset_access_list(configured_access_path)?;
    // The persisted write above is the ordering point: a daemon that could
    // have loaded the old Host acquired the lock before its load, so it is
    // visible here and is restarted or stopped; a daemon acquiring the lock
    // after this observation loads the unclaimed file written above.
    let Some(pid) = observe_running() else {
        return Ok(ClaimResetOutcome {
            cleared,
            restarted: false,
        });
    };
    let (daemon_access_path, plan) = match prepare(pid) {
        Ok(resolved) => resolved,
        Err(error) if error.downcast_ref::<DaemonConfigMismatch>().is_some() => {
            let mismatch = error
                .downcast_ref::<DaemonConfigMismatch>()
                .expect("matched above");
            if !mismatch.shares_access_file(configured_access_path) {
                // A different config with its own Access List proves this is
                // an unrelated instance: leave it running and report this
                // config's reset as succeeded.
                return Ok(ClaimResetOutcome {
                    cleared,
                    restarted: false,
                });
            }
            // The concurrent daemon may have loaded the old Host from the same
            // Access List before the reset write above. It cannot be restarted
            // under this config, so stop it to revoke that in-memory Host.
            return match stop_old(pid) {
                Ok(()) => Ok(ClaimResetOutcome {
                    cleared,
                    restarted: false,
                }),
                Err(stop_error) => Err(anyhow::anyhow!(
                    "认领已重置，但并发启动的 cola (PID {pid}) 使用同一访问名单且配置不同（{mismatch}）；\
                     停止该实例失败（{stop_error}），旧机主可能仍被它授权；请立即运行 `cola stop` 或手动终止该进程。"
                )),
            };
        }
        Err(error) => {
            return Err(stop_after_reset_failure(
                pid,
                "并发启动的 cola 校验失败",
                &error,
                stop_old(pid),
            ));
        }
    };
    let mut _daemon_guard = None;
    let cleared = if same_access_path(&daemon_access_path, configured_access_path) {
        match reset_access_list_locked(&daemon_access_path) {
            Ok(extra) => cleared || extra,
            Err(error) => {
                return Err(stop_after_reset_failure(
                    pid,
                    "并发实例的访问名单重置失败",
                    &error,
                    stop_old(pid),
                ));
            }
        }
    } else {
        match reset_access_list(&daemon_access_path) {
            Ok((extra, guard)) => {
                _daemon_guard = Some(guard);
                cleared || extra
            }
            Err(error) => {
                return Err(stop_after_reset_failure(
                    pid,
                    "并发实例的访问名单重置失败",
                    &error,
                    stop_old(pid),
                ));
            }
        }
    };
    match restart(plan) {
        Ok(()) => Ok(ClaimResetOutcome {
            cleared,
            restarted: true,
        }),
        Err(error) => Err(stop_after_reset_failure(pid, "重启失败", &error, stop_old(pid))),
    }
}

fn same_access_path(left: &std::path::Path, right: &std::path::Path) -> bool {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    normalize_config_path(left, &cwd) == normalize_config_path(right, &cwd)
}

fn reset_access_list(path: &std::path::Path) -> anyhow::Result<(bool, bridge::access::AccessLock)> {
    let guard = bridge::access::AccessLock::acquire(path)?;
    let cleared = reset_access_list_locked(path)?;
    Ok((cleared, guard))
}

fn reset_access_list_locked(path: &std::path::Path) -> anyhow::Result<bool> {
    let mut list = bridge::access::AccessList::load_read_only(path);
    Ok(list.reset_locked()?)
}

fn stop_after_reset_failure(
    pid: i32,
    what: &str,
    cause: &anyhow::Error,
    stop: anyhow::Result<()>,
) -> anyhow::Error {
    match stop {
        Ok(()) => anyhow::anyhow!(
            "认领已重置，但{what}（{cause}）；已停止旧 cola 实例 (PID {pid})，\
             旧机主不再被授权。请手动启动 cola 以打印新的认领码。"
        ),
        Err(stop_error) => anyhow::anyhow!(
            "认领已重置，但{what}（{cause}），且停止旧 cola 实例 (PID {pid}) 失败（{stop_error}）；\
             旧机主可能仍被旧实例授权，请立即运行 `cola stop` 或手动终止该进程。"
        ),
    }
}

/// The config file a running daemon loaded, resolved from its own argv, cwd,
/// and environment — the same fallback chain boot uses.
fn daemon_config_path(
    pid: i32,
    argv: Option<&[String]>,
    cwd: Option<&std::path::Path>,
    environ: Option<&[String]>,
    fallback_home: Option<&std::path::Path>,
) -> anyhow::Result<std::path::PathBuf> {
    let argv = argv.ok_or_else(|| {
        anyhow::anyhow!(
            "无法读取运行中 cola (PID {pid}) 的启动参数，无法确认它使用的配置文件；请先 `cola stop` 再操作。"
        )
    })?;
    let base = cwd.ok_or_else(|| {
        anyhow::anyhow!(
            "无法读取运行中 cola (PID {pid}) 的工作目录，无法确认它使用的配置文件；请先 `cola stop` 再操作。"
        )
    })?;
    if let Some(explicit) = config_flag_value(argv.get(1..).unwrap_or(&[]))? {
        let path = std::path::PathBuf::from(explicit);
        return Ok(if path.is_absolute() { path } else { base.join(path) });
    }
    let home = environ
        .and_then(home_from_environ)
        .or_else(|| fallback_home.map(std::path::Path::to_path_buf))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "无法确定运行中 cola (PID {pid}) 的用户目录，无法确认它使用的配置文件；请先 `cola stop` 再操作。"
            )
        })?;
    config::resolve_config_path(None, base, &home).ok_or_else(|| {
        anyhow::anyhow!("无法确定运行中 cola (PID {pid}) 使用的配置文件；请先 `cola stop` 再操作。")
    })
}

/// The `--config`/`-c` value in a daemon's own argv, if it was given one.
fn config_flag_value(args: &[String]) -> anyhow::Result<Option<String>> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        if arg == "--config" || arg == "-c" {
            let value = iter
                .next()
                .ok_or_else(|| anyhow::anyhow!("运行中 cola 的 `{arg}` 缺少路径"))?;
            return Ok(Some(value.clone()));
        }
        if let Some(value) = arg.strip_prefix("--config=") {
            anyhow::ensure!(!value.is_empty(), "运行中 cola 的 `--config=` 缺少路径");
            return Ok(Some(value.to_string()));
        }
        if let Some(rest) = arg.strip_prefix("-c")
            && !rest.is_empty()
        {
            let value = rest.strip_prefix('=').unwrap_or(rest);
            anyhow::ensure!(!value.is_empty(), "运行中 cola 的 `-c` 缺少路径");
            return Ok(Some(value.to_string()));
        }
    }
    Ok(None)
}

fn home_from_environ(environ: &[String]) -> Option<std::path::PathBuf> {
    let find = |key: &str| {
        environ.iter().find_map(|entry| {
            let (name, value) = entry.split_once('=')?;
            (name == key && !value.is_empty()).then(|| std::path::PathBuf::from(value))
        })
    };
    find("HOME").or_else(|| find("USERPROFILE"))
}

fn normalize_config_path(path: &std::path::Path, base: &std::path::Path) -> std::path::PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    crate::paths::canonical_or_plain(&absolute)
}

/// The observed daemon is proven to load a different config file: an
/// unrelated instance a concurrent-start path must leave running untouched.
#[derive(Debug)]
struct DaemonConfigMismatch {
    message: String,
    /// The Access List the daemon's own config resolves to, when that config
    /// could be read. `None` means its scope is unknown and must be treated as
    /// potentially shared.
    daemon_access_file: Option<std::path::PathBuf>,
}

impl DaemonConfigMismatch {
    fn shares_access_file(&self, configured_access_path: &std::path::Path) -> bool {
        let Some(daemon_access_file) = &self.daemon_access_file else {
            return true;
        };
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        normalize_config_path(daemon_access_file, &cwd) == normalize_config_path(configured_access_path, &cwd)
    }
}

impl std::fmt::Display for DaemonConfigMismatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for DaemonConfigMismatch {}

/// Refuse a reset aimed at a different config than the running daemon loaded:
/// restarting the daemon from its own argv would otherwise reload the other
/// Access List and keep the old Host authorized.
fn ensure_daemon_uses_config(
    pid: i32,
    target: &RestartTarget,
    environ: Option<&[String]>,
    cli_config: &std::path::Path,
) -> anyhow::Result<()> {
    ensure_daemon_uses_config_for(pid, target, environ, cli_config, "cola claim reset")
}

fn ensure_daemon_uses_config_for(
    pid: i32,
    target: &RestartTarget,
    environ: Option<&[String]>,
    cli_config: &std::path::Path,
    action: &str,
) -> anyhow::Result<()> {
    let fallback_home = dirs::home_dir();
    let daemon_path = daemon_config_path(
        pid,
        target.argv.as_deref(),
        target.cwd.as_deref(),
        environ,
        fallback_home.as_deref(),
    )?;
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    if normalize_config_path(cli_config, &cwd) != normalize_config_path(&daemon_path, &cwd) {
        let daemon_home = environ.and_then(home_from_environ).or_else(dirs::home_dir);
        let daemon_access_file = config::load_with_home(&daemon_path, daemon_home.as_deref())
            .ok()
            .map(|cfg| cfg.bridge.access_file);
        return Err(DaemonConfigMismatch {
            message: format!(
                "`{action}` 使用配置文件 {}，但运行中的 cola (PID {pid}) 使用 {}；\
                 请使用与该实例相同的 `--config`/工作目录再试，或先 `cola stop` 再操作。",
                cli_config.display(),
                daemon_path.display()
            ),
            daemon_access_file,
        }
        .into());
    }
    Ok(())
}

/// Preflight a running daemon for `claim reset`: prove the config identity and
/// resolve the config-dir-anchored Access List path, then preflight the restart
/// plan. Any failure returns before the Access List is touched.
fn prepare_claim_reset_restart(
    pid: i32,
    cli_config: &std::path::Path,
    configured_access_file: &std::path::Path,
) -> anyhow::Result<(std::path::PathBuf, PreparedRestart)> {
    let target = read_restart_target(pid);
    let environ = process::environ(pid);
    prepare_claim_reset_restart_for(
        pid,
        target,
        environ.as_deref(),
        cli_config,
        configured_access_file,
    )
}

fn prepare_claim_reset_restart_for(
    pid: i32,
    target: RestartTarget,
    environ: Option<&[String]>,
    cli_config: &std::path::Path,
    configured_access_file: &std::path::Path,
) -> anyhow::Result<(std::path::PathBuf, PreparedRestart)> {
    ensure_daemon_uses_config(pid, &target, environ, cli_config)?;
    let daemon_home_override = environ.and_then(home_from_environ);
    let daemon_home = daemon_home_override.clone().or_else(dirs::home_dir);
    let access_path = config::load_with_home(cli_config, daemon_home.as_deref())
        .map(|cfg| cfg.bridge.access_file)
        .unwrap_or_else(|_| {
            config::resolve_access_file_path(cli_config, configured_access_file, daemon_home.as_deref())
        });
    let restart = prepare_restart_for(pid, target)?.with_daemon_home(daemon_home_override.as_deref());
    Ok((access_path, restart))
}

fn confirm_claim_reset(running_pid: Option<i32>) -> anyhow::Result<bool> {
    let prompt = match running_pid {
        Some(pid) => format!(
            "⚠️ 重置机主认领并重启运行中的 cola (PID {pid})？旧机主将失去访问，新认领码写入启动日志。[y/N] "
        ),
        None => "⚠️ 重置机主认领？旧机主将失去访问，下次启动时打印新的认领码。[y/N] ".to_string(),
    };
    confirm(&prompt)
}

fn claim_cli(action: ClaimAction, explicit_config: &Option<String>) -> anyhow::Result<()> {
    let config_path = resolve_config_or_exit(explicit_config);
    let cfg = config::load(&config_path)?;
    match action {
        ClaimAction::Reset { yes } => claim_reset_cli(&config_path, &cfg.bridge.access_file, yes),
    }
}

fn claim_reset_cli(
    config_path: &std::path::Path,
    configured_access_file: &std::path::Path,
    assume_yes: bool,
) -> anyhow::Result<()> {
    let running = running_daemon_pid_for_config(config_path);
    if !assume_yes && std::io::stdin().is_terminal() && !confirm_claim_reset(running)? {
        println!("已取消。");
        return Ok(());
    }
    let outcome = claim_reset_at(
        configured_access_file,
        || running_daemon_pid_for_config(config_path),
        |pid| prepare_claim_reset_restart(pid, config_path, configured_access_file),
        execute_prepared_restart,
        replace_instance,
    )?;
    if outcome.restarted {
        println!("机主认领已重置并重启 cola；新的认领码已写入启动日志（用 `cola logs -n 100` 查看）。");
    } else if outcome.cleared {
        println!("机主认领已重置；下次启动 cola 时会打印新的认领码。");
    } else {
        println!("机主认领已是未认领状态；下次启动 cola 时会打印认领码。");
    }
    Ok(())
}

/// Whether `program` can be spawned: an existing file, or a bare name (no path
/// separator) that some `PATH` entry resolves. A path with a separator that does
/// not exist is not spawnable — the guard that keeps `cola restart` from
/// stopping an instance it then cannot bring back.
fn spawnable(program: &str) -> bool {
    let path = std::path::Path::new(program);
    if crate::update::is_executable_file(path) {
        return true;
    }
    if program.contains('/') || program.contains(std::path::MAIN_SEPARATOR) {
        return false;
    }
    std::env::var_os("PATH").is_some_and(|p| {
        std::env::split_paths(&p).any(|d| crate::update::is_executable_file(&d.join(program)))
    })
}

/// The arguments a detached restart re-execs with: the instance's own args plus
/// `--replace` (appended once) so the successor may take the singleton lock
/// while the old holder is still dying. Pure, so the `--replace` guarantee is
/// unit-testable without spawning.
fn restart_args(args: &[String]) -> Vec<String> {
    let mut all: Vec<String> = args.to_vec();
    if !all.iter().any(|a| a == "--replace") {
        all.push("--replace".to_string());
    }
    all
}

/// Spawn a detached cola from `exe` + `args`, appending `--replace` so it may
/// take the singleton lock left by the instance just terminated. `cwd` is the
/// instance's own working directory, when known.
fn spawn_detached(
    exe: &str,
    args: &[String],
    cwd: Option<&std::path::Path>,
    home: Option<&std::path::Path>,
) -> anyhow::Result<()> {
    use std::process::{Command, Stdio};
    let mut command = Command::new(exe);
    command
        .args(restart_args(args))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    if let Some(home) = home {
        command.env("HOME", home);
        #[cfg(windows)]
        command.env("USERPROFILE", home);
    }
    // Unix: put the child in its OWN process group, so a Ctrl-C in the caller's
    // terminal (SIGINT to the foreground process group) does not also hit the
    // replacement while `restart` waits for it to take the lock. Stdio is null,
    // so nothing is lost by leaving the terminal's group.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    // Windows: without a new process group / no console, the child stays tied to
    // the caller's console and a console close (the user closing the window)
    // sends it CTRL_CLOSE_EVENT, killing the replacement.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(windows_flags::detached_spawn_flags());
    }
    command
        .spawn()
        .map_err(|e| anyhow::anyhow!("无法启动新的 cola 实例（{exe}）：{e}"))?;
    Ok(())
}

/// The Singleton Lock's state, for `cola doctor`/`cola status` (ADR-0081): a
/// live holder is healthy, a stale file (dead PID) is reclaimable, and a file
/// naming a non-cola process is the PID-reuse hazard the takeover guards
/// against.
pub(crate) enum LockState {
    /// No lock file.
    Absent,
    /// A live cola holds it.
    Held(i32),
    /// The file names a PID that is not alive.
    Stale(i32),
    /// The file names a live process that is not cola.
    Foreign(i32),
    /// The file exists but cannot be read, or its content is not a PID (empty,
    /// corrupted). A normal start reclaims it (see `SingletonLock::acquire_at`),
    /// but it is a misconfiguration the doctor must surface, not a healthy pass.
    Malformed,
}

/// Read the Singleton Lock's state. Never fails: an unreadable/malformed file is
/// "absent" (a broken lock blocks nothing — the next start reclaims it).
pub(crate) fn lock_state() -> LockState {
    lock_state_at(&lock_file_path())
}

fn lock_state_at(path: &std::path::Path) -> LockState {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        // No file at all is the healthy "not running" case; a file that exists
        // but cannot be read (permissions, I/O) is a problem.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return LockState::Absent,
        Err(_) => return LockState::Malformed,
    };
    let Ok(pid) = raw.trim().parse::<i32>() else {
        return LockState::Malformed;
    };
    if !pid_alive(pid) {
        LockState::Stale(pid)
    } else if is_cola_process(pid) {
        LockState::Held(pid)
    } else {
        LockState::Foreign(pid)
    }
}

/// Wait until a daemon OTHER than `old_pid` holds the singleton lock — proof a
/// restart took effect. Bounded so a failed restart surfaces instead of hanging.
fn wait_for_new_daemon(old_pid: Option<i32>) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Some(pid) = running_daemon_pid()
            && Some(pid) != old_pid
        {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// Composition root: the one place allowed to name the adapter for introspection.
fn status_client(state: &status::ConfigState) -> Option<Arc<dyn backend::Backend>> {
    let cfg = state.cfg()?;
    target_client(cfg, &state.active_client()?.id)
}

/// Composition root: build the read-only probe for an explicit target Agent Client.
pub(crate) fn target_client(cfg: &config::Config, target_id: &str) -> Option<Arc<dyn backend::Backend>> {
    target_client_with_environment(cfg, target_id, || codex::discovery::Environment::from_env().ok())
}

fn target_client_with_environment(
    cfg: &config::Config,
    target_id: &str,
    codex_environment: impl FnOnce() -> Option<codex::discovery::Environment>,
) -> Option<Arc<dyn backend::Backend>> {
    let active = cfg.active_client().ok().filter(|active| active.id == target_id)?;
    match active.kind {
        config::ClientKind::Opencode => {
            let settings = active.opencode()?;
            Some(Arc::new(opencode_backend(cfg, settings)))
        }
        config::ClientKind::Codex => {
            let environment = codex_environment()?;
            Some(Arc::new(codex::lifecycle::CodexLifecycle::new(
                active.codex()?.clone(),
                environment,
                Box::new(codex::lifecycle::ManagedProbe),
            )))
        }
    }
}

fn opencode_backend(
    cfg: &config::Config,
    settings: &config::OpenCodeConfig,
) -> opencode::client::OpenCodeBackend {
    opencode::client::OpenCodeBackend::with_tasks(
        settings.model.as_deref(),
        settings,
        state::StateLayout::from_config(cfg),
        bridge::tasks::TasksHandle::new(),
    )
}

/// `cola status` (ADR-0081): resolve the config leniently, gather the snapshot,
/// and print it as text or JSON. A missing or broken config narrows the report
/// instead of failing.
async fn status_cli(
    json: bool,
    explicit_config: Option<&str>,
    log_path: &std::path::Path,
) -> anyhow::Result<()> {
    let state = status::ConfigState::from_env(explicit_config);
    let client = status_client(&state);
    let snapshot = status::gather(&state, log_path, client.as_deref()).await;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&status::render_json(&snapshot))?
        );
    } else {
        print!("{}", status::render(&snapshot));
    }
    Ok(())
}

impl Drop for SingletonLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn doctor_cli(
    config: Option<&str>,
    log_file: Option<&std::path::Path>,
    no_turn_check: bool,
    json: bool,
) -> anyhow::Result<()> {
    let log_path = log_file
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(default_log_path);
    let state = status::ConfigState::from_env(config);
    let client = status_client(&state);
    if !status::run_doctor(&state, &log_path, client.as_deref(), !no_turn_check, json).await? {
        std::process::exit(1);
    }
    Ok(())
}

/// The production local Agent Client probe for setup: it resolves the active
/// backend through the composition root and uses the ambient PATH for the
/// minimal scaffold decision.
struct LiveSetupProbe;

#[async_trait::async_trait]
impl setup::SetupProbe for LiveSetupProbe {
    fn command_on_path(&self, command: &str) -> bool {
        preflight::command_on_path(command, std::env::var_os("PATH").as_deref())
    }

    async fn run(&self, state: &status::ConfigState) -> preflight::PreflightReport {
        let client = status_client(state);
        preflight::local_preflight(state, client.as_deref(), false, false).await
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let _ = cli.companion_marker;

    // Print the version before any config/log/lock machinery (ADR-0027): a
    // version query must work even for a bot whose config is broken.
    if cli.version || matches!(cli.subcommand.as_ref(), Some(Subcommand::Version)) {
        println!("{}", version::display_version());
        return Ok(());
    }

    // Autostart registration doesn't need a config, a log file, or the
    // singleton lock — handle it before any of that machinery.
    if let Some(Subcommand::Autostart { action }) = cli.subcommand {
        return autostart::run(action);
    }
    if let Some(Subcommand::Companion { action }) = cli.subcommand {
        return companion::run(action, cli.config.as_deref()).await;
    }
    // Self-update is the same: no config, no log file, no lock (it may even run
    // to fix a bot whose config is broken). It prints its own progress.
    if let Some(Subcommand::Update { check }) = cli.subcommand {
        return update_cli(check).await;
    }
    // Stopping is config-free too: the lock path is fixed, and the command
    // must work on a bot whose config is broken (ADR-0039).
    if let Some(Subcommand::Stop { yes }) = cli.subcommand {
        return stop_cli(yes);
    }
    // Shell completions are pure when printed; `--install` writes only into the
    // invoking user's own completion directory. Either way: no config, no lock.
    if let Some(Subcommand::Completions {
        shell,
        install,
        dry_run,
    }) = cli.subcommand
    {
        return completions::run(shell, install, dry_run);
    }
    // Introspection (ADR-0081): read-only, config-light, and lock-free — all
    // three must work while cola is running and against a broken install.
    if let Some(Subcommand::Logs { follow, lines, date }) = &cli.subcommand {
        let log_path = cli.log_file.clone().unwrap_or_else(default_log_path);
        return logging::run_logs(&log_path, *follow, *lines, date.as_deref()).map_err(Into::into);
    }
    if let Some(Subcommand::Config { action }) = cli.subcommand {
        return config::run(action, cli.config.as_deref());
    }
    if let Some(Subcommand::Restart { yes }) = cli.subcommand {
        return restart_cli(yes);
    }
    if let Some(Subcommand::Claim { action }) = cli.subcommand {
        return claim_cli(action, &cli.config);
    }
    if let Some(Subcommand::Status { json }) = cli.subcommand {
        let log_path = cli.log_file.clone().unwrap_or_else(default_log_path);
        return status_cli(json, cli.config.as_deref(), &log_path).await;
    }
    if let Some(Subcommand::Setup { .. }) = &cli.subcommand {
        return setup_cli(&cli).await;
    }
    if matches!(&cli.subcommand, Some(Subcommand::Doctor { .. })) {
        return doctor_cli_from_cli(&cli).await;
    }
    // `[bridge] log_days` feeds the daily-rotating log writer; an interactive
    // first start with no valid config enters setup, while non-TTY fails fast.
    let config_path = setup::ensure_startup_config_from_env(cli.config.as_deref(), &LiveSetupProbe).await?;
    let mut cfg = config::load(&config_path)?;
    // ADR-0090 decision 5: one client is active per process. Resolve it once,
    // here — the resolved id is durable state (ticket #874), and folding its
    // OpenCode options into the effective config keeps every later reader on
    // one set of settings rather than re-interpreting `[clients.*]`.
    let active = cfg.resolve_active_client()?;
    require_supported_client(&active)?;
    // The one owner of the on-disk layout (ADR-0090 §6): every path below —
    // the log, the singleton lock, the Owned Server's pid record, the Session
    // sidecars — is derived from it rather than from a hand-joined `.cola`.
    let layout = state::StateLayout::from_config(&cfg);

    // Logs always append to a file (default ~/.cola/cola.log; --log-file
    // overrides) so a restart keeps history instead of wiping it like a shell
    // `>` redirect does. The file is ANSI-free and rotates daily: yesterday's
    // content moves to cola-YYYY-MM-DD.log, older files are swept after
    // `log_days`. When stdout is a real terminal it mirrors the logs too (with
    // ANSI); a redirected stdout gets no cola logs, so the redirect target
    // stays clean and the file is authoritative. `logging` owns the wiring —
    // including the mirror layer's own field formatter, which keeps its
    // span-fields extension private (see `logging::subscriber`).
    let log_path = cli.log_file.clone().unwrap_or_else(|| layout.log());
    let daily = logging::DailyLog::new(log_path.clone(), cfg.bridge.log_days)?;
    // The mirror layer's default writer is the `fn() -> Stdout` maker, which
    // is what implements `MakeWriter` (a bare `Stdout` does not).
    let mirror = std::io::stdout()
        .is_terminal()
        .then_some(std::io::stdout as fn() -> std::io::Stdout);
    logging::subscriber(
        daily,
        mirror,
        EnvFilter::try_from_default_env().unwrap_or_else(|_| "cola=info".into()),
    )
    .init();
    tracing::info!("logging to {}", log_path.display());
    // Every boot records the exact build in the log so a report can be traced
    // back to a release or a dev build (ADR-0027).
    tracing::info!("{}", version::display_version());

    // Grab the singleton lock BEFORE touching the network or the store — a
    // duplicate cola must die before it can double-connect to the Feishu WS. A
    // live owner is either taken over (via `--replace`, or interactively after
    // a y/N prompt) or refused with a clear message. `/restart` re-execs with
    // `--replace`, so the restarted process always holds replacement rights.
    let _lock = match SingletonLock::acquire()? {
        AcquireOutcome::Acquired(lock) => lock,
        AcquireOutcome::HeldByInstance { pid } => {
            let replace = cli.replace || (std::io::stdin().is_terminal() && confirm_replace(pid)?);
            if !replace {
                anyhow::bail!(
                    "另一个 cola 实例（PID {}）正在运行，拒绝启动重复实例（会双处理飞书事件）。\n\
                     要接管，请用 `cola --replace` 启动，或在飞书里给旧实例发 /restart。",
                    pid
                );
            }
            tracing::warn!("replacing running cola instance (PID {})", pid);
            replace_instance(pid)?;
            // The old owner is dead; re-acquire (it may linger as a zombie,
            // which `acquire_at` treats as stale and reclaims).
            match SingletonLock::acquire()? {
                AcquireOutcome::Acquired(lock) => lock,
                AcquireOutcome::HeldByInstance { pid } => {
                    anyhow::bail!("另一个 cola 实例（PID {}）在替换后仍占用锁，放弃启动", pid)
                }
            }
        }
    };

    let feishu_client = feishu::client::Client::new(cfg.feishu.clone());

    // One client is active per process (ADR-0090 §5), selected by `kind`. Each
    // arm constructs its adapter through the same neutral seam; the bridge
    // below only ever sees `Arc<dyn Backend>`.
    let (backend, server_url): (Arc<dyn backend::Backend>, String) = match active.kind {
        config::ClientKind::Opencode => {
            let client = opencode::client::OpenCodeBackend::with_tasks(
                cfg.opencode.model.as_deref(),
                &cfg.opencode,
                layout.clone(),
                bridge::tasks::TasksHandle::new(),
            );
            let eager = cfg.opencode.start_server == config::ServerStartPolicy::Eager;
            let url = attach_at_boot(&client, eager).await?;
            if url.is_empty() {
                tracing::info!(
                    "No shared OpenCode server running; {}",
                    match cfg.opencode.start_server {
                        config::ServerStartPolicy::Never => "attach-only mode (`start_server = \"never\"`)",
                        _ => "lazy start — attach to a server or spawn an Owned Server at the first prompt",
                    }
                );
            }
            (Arc::new(client), url)
        }
        config::ClientKind::Codex => {
            let settings = match &active.settings {
                config::ClientSettings::Codex(settings) => settings.clone(),
                config::ClientSettings::Opencode(_) => unreachable!("the arm selects codex settings"),
            };
            crate::codex::computer_use_host::spawn_if_enabled(settings.capabilities.computer_use);
            let environment = codex::discovery::Environment::from_env()?;
            // ADR-0090's authorship consequence: Codex assigns its own turn
            // ids, so the record of turns cola started is durable and
            // client-scoped; without it a restart reports cola's own turn as
            // an External Message.
            let authored = codex::Authorship::open(layout.authored_turns(), &active.id)?;
            let client =
                codex::CodexLifecycle::new(settings.clone(), environment, Box::new(codex::ManagedProbe))
                    .with_authorship(authored);
            let eager = settings.connection.start_server == config::ServerStartPolicy::Eager;
            let url = attach_at_boot(&client, eager).await?;
            (Arc::new(client), url)
        }
    };

    tracing::info!(
        "cola starting — client: {} ({}), endpoint: {}, Feishu app: {}",
        active.id,
        active.kind,
        if server_url.is_empty() {
            "<lazy — attach or spawn at the first prompt>"
        } else {
            server_url.as_str()
        },
        cfg.feishu.app_id
    );

    let app = Arc::new(bridge::App::with_layout(
        cfg.clone(),
        layout,
        config_path,
        backend,
        Arc::new(feishu_client),
    )?);

    app.run().await?;

    Ok(())
}

/// Print progress to stdout for the `cola update` CLI.
struct CliReporter;

#[async_trait::async_trait]
impl update::UpdateReporter for CliReporter {
    async fn report(&self, msg: String) {
        println!("{msg}");
    }
}

async fn setup_cli(cli: &Cli) -> anyhow::Result<()> {
    let Some(Subcommand::Setup {
        choose_app,
        include_optional,
        json,
    }) = &cli.subcommand
    else {
        anyhow::bail!("内部错误：setup_cli 未收到 setup 子命令");
    };
    let choice = setup::SetupChoice::from_flag(*choose_app);
    setup::run_cli_from_env(
        cli.config.as_deref(),
        choice,
        *include_optional,
        *json,
        &LiveSetupProbe,
    )
    .await
}

async fn doctor_cli_from_cli(cli: &Cli) -> anyhow::Result<()> {
    let Some(Subcommand::Doctor {
        no_turn_check,
        check_turn: _,
        json,
    }) = &cli.subcommand
    else {
        anyhow::bail!("内部错误：未收到 doctor 子命令");
    };
    doctor_cli(
        cli.config.as_deref(),
        cli.log_file.as_deref(),
        *no_turn_check,
        *json,
    )
    .await
}

/// `cola update [--check]`: report the update situation per install channel
/// (ADR-0030). A GitHub Releases install downloads, verifies and replaces the
/// binary, then restarts the daemon through its OS supervisor when one is
/// registered; otherwise the user gets a hint that depends on whether a daemon
/// is actually running — `/restart` in Feishu only makes sense when one is
/// (ADR-0015). A cargo-tracked install downloads nothing: it prints the cargo
/// command that applies the update.
async fn update_cli(check_only: bool) -> anyhow::Result<()> {
    let mode = if check_only {
        update::UpdateMode::Check
    } else {
        update::UpdateMode::Apply
    };
    if let update::UpdateOutcome::Updated(v) = update::run_update(&CliReporter, mode).await {
        match update::restart_cli(running_daemon_pid().is_some()) {
            None => println!("已更新到 {v}，已通过系统监督者重启。"),
            Some(hint) => println!("已更新到 {v}。{hint}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ticket #883: the turn probe is on by default, `--no-turn-check` is the
    /// opt-out, and the previous release's `--check-turn` remains accepted as a
    /// hidden no-op alias.
    #[test]
    fn doctor_flags_keep_the_legacy_alias_and_the_opt_out() {
        let plain = Cli::try_parse_from(["cola", "doctor"]).expect("plain doctor parses");
        assert!(matches!(
            plain.subcommand,
            Some(Subcommand::Doctor {
                no_turn_check: false,
                check_turn: false,
                json: false,
            })
        ));

        let legacy = Cli::try_parse_from(["cola", "doctor", "--check-turn"]).expect("legacy alias parses");
        assert!(matches!(
            legacy.subcommand,
            Some(Subcommand::Doctor {
                no_turn_check: false,
                check_turn: true,
                ..
            })
        ));

        let opted_out = Cli::try_parse_from(["cola", "doctor", "--no-turn-check"]).expect("opt-out parses");
        assert!(matches!(
            opted_out.subcommand,
            Some(Subcommand::Doctor {
                no_turn_check: true,
                ..
            })
        ));
    }

    /// Ticket #1387: `cola setup` is a top-level subcommand listed in help.
    #[test]
    fn setup_parses_and_is_listed_in_help() {
        let parsed = Cli::try_parse_from(["cola", "setup"]).expect("setup parses");
        assert!(matches!(
            parsed.subcommand,
            Some(Subcommand::Setup {
                choose_app: false,
                include_optional: false,
                json: false,
            })
        ));
        let help = <Cli as clap::CommandFactory>::command()
            .render_long_help()
            .to_string();
        assert!(help.contains("setup"), "top-level help lists setup: {help}");
    }

    #[test]
    fn setup_choose_app_flag_parses() {
        let parsed = Cli::try_parse_from(["cola", "setup", "--choose-app"]).expect("choose flag parses");
        assert!(matches!(
            parsed.subcommand,
            Some(Subcommand::Setup {
                choose_app: true,
                include_optional: false,
                ..
            })
        ));
    }

    #[test]
    fn setup_include_optional_flag_parses() {
        let parsed =
            Cli::try_parse_from(["cola", "setup", "--include-optional"]).expect("optional flag parses");
        assert!(matches!(
            parsed.subcommand,
            Some(Subcommand::Setup {
                choose_app: false,
                include_optional: true,
                ..
            })
        ));
    }

    #[test]
    fn setup_and_doctor_json_flags_parse() {
        let setup = Cli::try_parse_from(["cola", "setup", "--json"]).expect("setup --json parses");
        assert!(matches!(
            setup.subcommand,
            Some(Subcommand::Setup { json: true, .. })
        ));
        let doctor = Cli::try_parse_from(["cola", "doctor", "--json"]).expect("doctor --json parses");
        assert!(matches!(
            doctor.subcommand,
            Some(Subcommand::Doctor { json: true, .. })
        ));
    }

    /// Ticket #1386: `cola claim reset` parses as a subcommand (with `-y`) and
    /// the `claim` group is discoverable in `cola --help`.
    #[test]
    fn claim_reset_parses_and_is_listed_in_help() {
        let plain = Cli::try_parse_from(["cola", "claim", "reset"]).expect("claim reset parses");
        assert!(matches!(
            plain.subcommand,
            Some(Subcommand::Claim {
                action: ClaimAction::Reset { yes: false },
            })
        ));

        let yes = Cli::try_parse_from(["cola", "claim", "reset", "-y"]).expect("-y parses");
        assert!(matches!(
            yes.subcommand,
            Some(Subcommand::Claim {
                action: ClaimAction::Reset { yes: true },
            })
        ));

        let help = <Cli as clap::CommandFactory>::command()
            .render_long_help()
            .to_string();
        assert!(
            help.contains("claim"),
            "top-level help lists the claim group: {help}"
        );
    }

    #[test]
    fn claim_reset_restarts_when_a_daemon_is_running() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("access.json");
        let mut list = crate::bridge::access::AccessList::load(&path);
        assert!(list.claim("ou_alice").unwrap());

        let mut prepared = false;
        let mut restarted = false;
        let mut stopped = false;
        let outcome = claim_reset_at(
            &path,
            || Some(4242),
            |pid| {
                assert_eq!(pid, 4242);
                prepared = true;
                Ok((path.clone(), ()))
            },
            |()| {
                restarted = true;
                Ok(())
            },
            |_| {
                stopped = true;
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(
            outcome,
            ClaimResetOutcome {
                cleared: true,
                restarted: true,
            }
        );
        assert!(prepared, "a running daemon must be preflighted before the reset");
        assert!(restarted, "a running daemon must be restarted");
        assert!(!stopped, "a successful restart must not stop the old daemon");
        assert_eq!(crate::bridge::access::AccessList::load(&path).host(), None);
    }

    #[test]
    fn claim_reset_does_not_restart_when_no_daemon_runs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("access.json");
        let mut list = crate::bridge::access::AccessList::load(&path);
        assert!(list.claim("ou_alice").unwrap());

        let mut prepared = false;
        let mut restarted = false;
        let mut stopped = false;
        let outcome = claim_reset_at(
            &path,
            || None,
            |_| -> anyhow::Result<(std::path::PathBuf, ())> {
                prepared = true;
                Ok((path.clone(), ()))
            },
            |()| {
                restarted = true;
                Ok(())
            },
            |_| {
                stopped = true;
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(
            outcome,
            ClaimResetOutcome {
                cleared: true,
                restarted: false,
            }
        );
        assert!(
            !prepared,
            "without a running daemon there is no restart to preflight"
        );
        assert!(!restarted, "without a running daemon restart must not be invoked");
        assert!(
            !stopped,
            "without a running daemon there is no old instance to stop"
        );
        assert_eq!(crate::bridge::access::AccessList::load(&path).host(), None);
    }

    #[test]
    fn claim_reset_resets_a_config_dir_relative_access_file_without_a_daemon() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = root.path().join("config");
        let old_cli_cwd = root.path().join("cli");
        for dir in [&config_dir, &old_cli_cwd] {
            std::fs::create_dir_all(dir.join("state")).unwrap();
        }
        let config_path = config_dir.join("cola.toml");
        std::fs::write(
            &config_path,
            "[feishu]\napp_id=\"a\"\napp_secret=\"s\"\n[bridge]\naccess_file=\"state/access.json\"\n",
        )
        .unwrap();
        let config_access = crate::paths::canonical_or_plain(&config_dir).join("state/access.json");
        let mut config_list = crate::bridge::access::AccessList::load(&config_access);
        assert!(config_list.claim("ou_config_host").unwrap());
        let old_cli_access = old_cli_cwd.join("state/access.json");
        let mut old_cli_list = crate::bridge::access::AccessList::load(&old_cli_access);
        assert!(old_cli_list.claim("ou_cli_host").unwrap());

        let configured = config::load(&config_path).unwrap().bridge.access_file;
        assert_eq!(configured, config_access);
        assert!(
            configured.is_absolute(),
            "a relative access_file must be anchored to an absolute config-dir path"
        );

        let mut prepared = false;
        let mut restarted = false;
        let mut stopped = false;
        let outcome = claim_reset_at(
            &configured,
            || None,
            |_| -> anyhow::Result<(std::path::PathBuf, ())> {
                prepared = true;
                Ok((configured.clone(), ()))
            },
            |()| {
                restarted = true;
                Ok(())
            },
            |_| {
                stopped = true;
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(
            outcome,
            ClaimResetOutcome {
                cleared: true,
                restarted: false,
            }
        );
        assert!(!prepared, "without a daemon there is no preflight");
        assert!(!restarted, "without a daemon there is no restart");
        assert!(!stopped, "without a daemon there is no old instance to stop");
        let reloaded = config::load(&config_path).unwrap().bridge.access_file;
        assert_eq!(
            reloaded, config_access,
            "a later load from any cwd sees the same config-dir anchored path"
        );
        assert_eq!(
            crate::bridge::access::AccessList::load(&reloaded).host(),
            None,
            "the next start from any cwd loads the unclaimed Access List"
        );
        assert_eq!(
            crate::bridge::access::AccessList::load(&old_cli_access).host(),
            Some("ou_cli_host"),
            "the old CLI-cwd Access List must be untouched"
        );
    }

    #[test]
    fn claim_reset_refusal_does_not_restart_the_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("access.json");
        let raw = r#"{"version":3,"host":"ou_alice"}"#;
        std::fs::write(&path, raw).unwrap();

        let mut restarted = false;
        let mut stopped = false;
        let error = claim_reset_at(
            &path,
            || Some(4242),
            |_| Ok((path.clone(), ())),
            |()| {
                restarted = true;
                Ok(())
            },
            |_| {
                stopped = true;
                Ok(())
            },
        )
        .expect_err("an unsupported version must be refused");

        assert!(error.to_string().contains("unsupported"), "got: {error}");
        assert!(!restarted, "a refused reset must not touch the running daemon");
        assert!(!stopped, "a refused reset must not stop the running daemon");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
    }

    /// Finding 2: a failed restart preflight must abort before touching the
    /// Access List, leaving the claimed file byte-for-byte intact.
    #[test]
    fn claim_reset_preflight_failure_leaves_the_claimed_list_intact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("access.json");
        let mut list = crate::bridge::access::AccessList::load(&path);
        assert!(list.claim("ou_alice").unwrap());
        let before = std::fs::read_to_string(&path).unwrap();

        let mut restarted = false;
        let mut stopped = false;
        let error = claim_reset_at(
            &path,
            || Some(4242),
            |pid| {
                prepare_restart_for(
                    pid,
                    RestartTarget {
                        argv: Some(vec!["/nonexistent/cola".to_string()]),
                        exe: None,
                        cwd: None,
                        supervisor_command: None,
                        supervisor_owns: false,
                    },
                )
                .map(|plan| (path.clone(), plan))
            },
            |_prepared| {
                restarted = true;
                Ok(())
            },
            |_| {
                stopped = true;
                Ok(())
            },
        )
        .expect_err("an unspawnable replacement must fail preflight");

        assert!(
            error.to_string().contains("无法定位"),
            "the preflight error names the missing executable: {error}"
        );
        assert!(!restarted, "a failed preflight must not restart the daemon");
        assert!(!stopped, "a failed preflight must not stop the daemon");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "a failed preflight must leave the claimed Access List byte-for-byte unchanged"
        );
        assert_eq!(
            crate::bridge::access::AccessList::load(&path).host(),
            Some("ou_alice")
        );
    }

    /// Finding 1: a reset aimed at a different config than the running daemon
    /// loaded must be refused before mutating anything.
    #[test]
    fn claim_reset_refuses_a_config_mismatch_with_the_running_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let config_a = dir.path().join("a.toml");
        let config_b = dir.path().join("b.toml");
        std::fs::write(&config_a, "[feishu]\napp_id=\"a\"\napp_secret=\"s\"\n").unwrap();
        std::fs::write(&config_b, "[feishu]\napp_id=\"b\"\napp_secret=\"s\"\n").unwrap();
        let target = RestartTarget {
            argv: Some(vec![
                "cola".to_string(),
                "--config".to_string(),
                config_a.to_string_lossy().into_owned(),
            ]),
            exe: None,
            cwd: Some(dir.path().to_path_buf()),
            supervisor_command: None,
            supervisor_owns: false,
        };

        let error = ensure_daemon_uses_config(4242, &target, None, &config_b)
            .expect_err("a different --config must be refused");
        let message = error.to_string();
        assert!(
            message.contains("a.toml") && message.contains("b.toml"),
            "the refusal names both configs: {message}"
        );
        assert!(
            message.contains("cola stop"),
            "the refusal tells the user how to recover: {message}"
        );
        ensure_daemon_uses_config(4242, &target, None, &config_a)
            .expect("the daemon's own config is accepted");
    }

    /// A relative `access_file` resolves against the config file's directory,
    /// not the running daemon's cwd nor the reset CLI's: all consumers target
    /// the same config-dir file from any process cwd.
    #[test]
    fn claim_reset_resolves_a_relative_access_file_against_the_config_dir() {
        let root = tempfile::tempdir().unwrap();
        let config_dir = root.path().join("config");
        let daemon_cwd = root.path().join("srv/cola");
        let cli_cwd = root.path().join("tmp");
        for dir in [&config_dir, &daemon_cwd, &cli_cwd] {
            std::fs::create_dir_all(dir.join("state")).unwrap();
        }
        let config_path = config_dir.join("cola.toml");
        std::fs::write(
            &config_path,
            "[feishu]\napp_id=\"a\"\napp_secret=\"s\"\n[bridge]\naccess_file=\"state/access.json\"\n",
        )
        .unwrap();
        let config_access = crate::paths::canonical_or_plain(&config_dir).join("state/access.json");
        let daemon_access = daemon_cwd.join("state/access.json");
        let cli_access = cli_cwd.join("state/access.json");
        let mut config_list = crate::bridge::access::AccessList::load(&config_access);
        assert!(config_list.claim("ou_config_host").unwrap());
        let mut daemon_list = crate::bridge::access::AccessList::load(&daemon_access);
        assert!(daemon_list.claim("ou_daemon_host").unwrap());
        let mut cli_list = crate::bridge::access::AccessList::load(&cli_access);
        assert!(cli_list.claim("ou_cli_host").unwrap());

        let configured = config::load(&config_path).unwrap().bridge.access_file;
        assert_eq!(configured, config_access);

        let exe = std::env::current_exe().unwrap();
        let argv = vec![
            exe.to_string_lossy().into_owned(),
            "--config".to_string(),
            config_path.to_string_lossy().into_owned(),
        ];
        let relative = std::path::PathBuf::from("state/access.json");
        let mut restarted = false;
        let outcome = claim_reset_at(
            &cli_access,
            || Some(4242),
            |pid| {
                let (access_path, plan) = prepare_claim_reset_restart_for(
                    pid,
                    RestartTarget {
                        argv: Some(argv.clone()),
                        exe: Some(exe.clone()),
                        cwd: Some(daemon_cwd.clone()),
                        supervisor_command: None,
                        supervisor_owns: false,
                    },
                    None,
                    &config_path,
                    &relative,
                )?;
                assert_eq!(
                    access_path, config_access,
                    "a relative access_file must resolve against the config directory"
                );
                Ok((access_path, plan))
            },
            |_prepared| {
                restarted = true;
                Ok(())
            },
            |_| Ok(()),
        )
        .unwrap();

        assert_eq!(
            outcome,
            ClaimResetOutcome {
                cleared: true,
                restarted: true,
            }
        );
        assert!(restarted);
        assert_eq!(
            crate::bridge::access::AccessList::load(&config_access).host(),
            None,
            "the config-dir Access List must be the one reset"
        );
        assert_eq!(
            crate::bridge::access::AccessList::load(&daemon_access).host(),
            Some("ou_daemon_host"),
            "the daemon-cwd Access List must be untouched"
        );
        assert_eq!(
            crate::bridge::access::AccessList::load(&cli_access).host(),
            Some("ou_cli_host"),
            "the CLI-cwd Access List must be untouched"
        );
    }

    #[test]
    fn claim_reset_uses_the_daemons_home_for_a_default_access_file() {
        let root = tempfile::tempdir().unwrap();
        let config_path = root.path().join("cola.toml");
        std::fs::write(&config_path, "[feishu]\napp_id=\"a\"\napp_secret=\"s\"\n").unwrap();
        let daemon_home = root.path().join("daemon-home");
        let cli_home = root.path().join("cli-home");
        std::fs::create_dir_all(&daemon_home).unwrap();
        std::fs::create_dir_all(&cli_home).unwrap();
        let daemon_access = crate::state::StateLayout::for_home(&daemon_home).access_file();
        let cli_access = crate::state::StateLayout::for_home(&cli_home).access_file();
        let mut daemon_list = crate::bridge::access::AccessList::load(&daemon_access);
        assert!(daemon_list.claim("ou_daemon_host").unwrap());
        let mut cli_list = crate::bridge::access::AccessList::load(&cli_access);
        assert!(cli_list.claim("ou_cli_host").unwrap());
        let exe = std::env::current_exe().unwrap();
        let argv = vec![
            exe.to_string_lossy().into_owned(),
            "--config".to_string(),
            config_path.to_string_lossy().into_owned(),
        ];
        let environ = vec![format!("HOME={}", daemon_home.display())];
        let mut restarted = false;
        let outcome = claim_reset_at(
            &cli_access,
            || Some(4242),
            |pid| {
                prepare_claim_reset_restart_for(
                    pid,
                    RestartTarget {
                        argv: Some(argv.clone()),
                        exe: Some(exe.clone()),
                        cwd: Some(root.path().to_path_buf()),
                        supervisor_command: None,
                        supervisor_owns: false,
                    },
                    Some(&environ),
                    &config_path,
                    &cli_access,
                )
            },
            |plan| {
                let RestartPlan::Direct(direct) = &plan.plan else {
                    panic!("a target without a supervisor must restart directly");
                };
                assert_eq!(
                    direct.home.as_deref(),
                    Some(daemon_home.as_path()),
                    "the replacement must inherit the daemon's HOME"
                );
                restarted = true;
                Ok(())
            },
            |_| Ok(()),
        )
        .unwrap();

        assert_eq!(
            outcome,
            ClaimResetOutcome {
                cleared: true,
                restarted: true,
            }
        );
        assert!(restarted);
        assert_eq!(
            crate::bridge::access::AccessList::load(&daemon_access).host(),
            None,
            "the daemon-home Access List must be cleared"
        );
        assert_eq!(
            crate::bridge::access::AccessList::load(&cli_access).host(),
            Some("ou_cli_host"),
            "the CLI-home Access List is a different store and stays untouched"
        );
    }

    #[test]
    fn daemon_selection_finds_the_matching_daemon_when_the_lock_holder_differs() {
        let mut matches = |pid: i32| match pid {
            100 => Some(false),
            200 => Some(true),
            _ => None,
        };
        assert_eq!(
            select_matching_daemon(Some(100), &mut matches, [300, 200]),
            Some(200),
            "a mismatched lock holder must not hide the daemon that owns this config"
        );
        assert_eq!(
            select_matching_daemon(Some(100), |_| Some(true), [200]),
            Some(100)
        );
        assert_eq!(
            select_matching_daemon(Some(100), |_| None, [200]),
            Some(100),
            "an unclassifiable lock holder is kept for preflight refusal"
        );
        assert_eq!(
            select_matching_daemon(None, |pid| (pid == 300).then_some(true), [200, 300]),
            Some(300)
        );
    }

    #[test]
    fn daemon_scan_skips_cli_subcommands() {
        let argv = |parts: &[&str]| parts.iter().map(|part| part.to_string()).collect::<Vec<_>>();
        assert_eq!(argv_subcommand(&argv(&["cola", "claim", "reset"])), Some("claim"));
        assert_eq!(
            argv_subcommand(&argv(&["cola", "--config", "x.toml", "status"])),
            Some("status")
        );
        assert_eq!(
            argv_subcommand(&argv(&["cola", "--config=x.toml", "--replace"])),
            None
        );
        assert_eq!(
            argv_subcommand(&argv(&["cola", "-l", "x.log", "--replace"])),
            None
        );
        assert_eq!(
            argv_subcommand(&argv(&[
                "cola",
                "--companion-marker",
                "42",
                "--config",
                "x.toml",
                "status"
            ])),
            Some("status"),
            "the hidden companion marker and its PID are global options, not a subcommand"
        );
        assert_eq!(
            argv_subcommand(&argv(&["cola", "--companion-marker=42", "--replace"])),
            None
        );
    }

    #[test]
    fn claim_reset_refuses_when_the_daemon_cwd_is_unknown() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("access.json");
        let mut list = crate::bridge::access::AccessList::load(&path);
        assert!(list.claim("ou_alice").unwrap());
        let before = std::fs::read_to_string(&path).unwrap();
        let config_path = root.path().join("cola.toml");
        std::fs::write(
            &config_path,
            "[feishu]\napp_id=\"a\"\napp_secret=\"s\"\n[bridge]\naccess_file=\"state/access.json\"\n",
        )
        .unwrap();
        let exe = std::env::current_exe().unwrap();
        let argv = vec![
            exe.to_string_lossy().into_owned(),
            "--config".to_string(),
            config_path.to_string_lossy().into_owned(),
        ];

        let mut restarted = false;
        let mut stopped = false;
        let error = claim_reset_at(
            &path,
            || Some(4242),
            |pid| {
                prepare_claim_reset_restart_for(
                    pid,
                    RestartTarget {
                        argv: Some(argv.clone()),
                        exe: Some(exe.clone()),
                        cwd: None,
                        supervisor_command: None,
                        supervisor_owns: false,
                    },
                    None,
                    &config_path,
                    std::path::Path::new("state/access.json"),
                )
            },
            |_prepared| {
                restarted = true;
                Ok(())
            },
            |_| {
                stopped = true;
                Ok(())
            },
        )
        .expect_err("an unknown daemon cwd must be refused before mutating");

        assert!(
            error.to_string().contains("工作目录"),
            "the refusal names the missing working directory: {error}"
        );
        assert!(!restarted, "an unknown cwd must not restart the daemon");
        assert!(!stopped, "an unknown cwd must not stop the daemon");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        assert_eq!(
            crate::bridge::access::AccessList::load(&path).host(),
            Some("ou_alice")
        );
    }

    /// Critical finding: a restart failure AFTER the disk reset must stop the
    /// verified old daemon so it cannot keep authorizing the old Host from
    /// memory against an unclaimed disk.
    #[test]
    fn claim_reset_stops_the_old_daemon_when_restart_fails_after_reset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("access.json");
        let mut list = crate::bridge::access::AccessList::load(&path);
        assert!(list.claim("ou_alice").unwrap());

        let mut stopped_pid = None;
        let error = claim_reset_at(
            &path,
            || Some(4242),
            |_| Ok((path.clone(), ())),
            |()| Err(anyhow::anyhow!("supervisor restart and spawn failed")),
            |pid| {
                stopped_pid = Some(pid);
                Ok(())
            },
        )
        .expect_err("a failed restart must not report success");

        assert_eq!(
            stopped_pid,
            Some(4242),
            "the old daemon must be stopped when restart fails after reset"
        );
        let message = error.to_string();
        assert!(
            message.contains("supervisor restart and spawn failed"),
            "the error preserves the restart failure: {message}"
        );
        assert!(
            message.contains("4242"),
            "the error names the old daemon it stopped: {message}"
        );
        assert_eq!(
            crate::bridge::access::AccessList::load(&path).host(),
            None,
            "the disk reset stays in place"
        );
        let access = crate::bridge::access::Access::new(path);
        assert_eq!(
            access.decide(Some("ou_alice"), true, "hi"),
            crate::bridge::access::Decision::Deny(crate::bridge::access::DenyReason::Unclaimed),
            "a fresh instance denies the old Host"
        );
    }

    #[test]
    fn claim_reset_reports_both_errors_when_stopping_the_old_daemon_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("access.json");
        let mut list = crate::bridge::access::AccessList::load(&path);
        assert!(list.claim("ou_alice").unwrap());

        let mut stopped_pid = None;
        let error = claim_reset_at(
            &path,
            || Some(4242),
            |_| Ok((path.clone(), ())),
            |()| Err(anyhow::anyhow!("restart exploded")),
            |pid| {
                stopped_pid = Some(pid);
                Err(anyhow::anyhow!("stop exploded"))
            },
        )
        .expect_err("both failures must be reported as an error");

        assert_eq!(stopped_pid, Some(4242), "stopping the old daemon was attempted");
        let message = error.to_string();
        assert!(message.contains("restart exploded"), "got: {message}");
        assert!(message.contains("stop exploded"), "got: {message}");
        assert!(message.contains("4242"), "got: {message}");
        assert_eq!(
            crate::bridge::access::AccessList::load(&path).host(),
            None,
            "the disk reset stays in place"
        );
    }

    /// Critical finding: a daemon that starts between the initial no-daemon
    /// check and the reset write must be observed after the write and
    /// restarted so it reloads unclaimed instead of serving the old Host.
    #[test]
    fn claim_reset_handles_a_daemon_that_appears_during_the_reset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("access.json");
        let mut list = crate::bridge::access::AccessList::load(&path);
        assert!(list.claim("ou_alice").unwrap());

        let mut observations = [None, Some(4242)].into_iter();
        let mut prepared = false;
        let mut restarted = false;
        let mut stopped = false;
        let outcome = claim_reset_at(
            &path,
            || observations.next().flatten(),
            |pid| {
                assert_eq!(pid, 4242);
                prepared = true;
                Ok((path.clone(), ()))
            },
            |()| {
                restarted = true;
                Ok(())
            },
            |_| {
                stopped = true;
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(
            outcome,
            ClaimResetOutcome {
                cleared: true,
                restarted: true,
            }
        );
        assert!(
            prepared,
            "the appeared daemon must be preflighted after the reset"
        );
        assert!(
            restarted,
            "the appeared daemon must be restarted to reload unclaimed"
        );
        assert!(!stopped, "a successful restart must not stop it");
        assert_eq!(crate::bridge::access::AccessList::load(&path).host(), None);
        let access = crate::bridge::access::Access::new(path);
        assert_eq!(
            access.decide(Some("ou_alice"), true, "hi"),
            crate::bridge::access::Decision::Deny(crate::bridge::access::DenyReason::Unclaimed)
        );
    }

    #[test]
    fn claim_reset_leaves_an_unrelated_daemon_that_appears_during_the_reset_untouched() {
        let root = tempfile::tempdir().unwrap();
        let config_a = root.path().join("a.toml");
        let config_b = root.path().join("b.toml");
        std::fs::write(&config_a, "[feishu]\napp_id=\"a\"\napp_secret=\"s\"\n").unwrap();
        std::fs::write(&config_b, "[feishu]\napp_id=\"b\"\napp_secret=\"s\"\n").unwrap();
        let access_a = root.path().join("access_a.json");
        let access_b = root.path().join("access_b.json");
        let mut list_a = crate::bridge::access::AccessList::load(&access_a);
        assert!(list_a.claim("ou_alice").unwrap());
        let mut list_b = crate::bridge::access::AccessList::load(&access_b);
        assert!(list_b.claim("ou_bob").unwrap());

        let mut observations = [None, Some(4242)].into_iter();
        let mut restarted = false;
        let mut stopped = false;
        let outcome = claim_reset_at(
            &access_a,
            || observations.next().flatten(),
            |pid| {
                prepare_claim_reset_restart_for(
                    pid,
                    RestartTarget {
                        argv: Some(vec![
                            "cola".to_string(),
                            "--config".to_string(),
                            config_b.to_string_lossy().into_owned(),
                        ]),
                        exe: None,
                        cwd: Some(root.path().to_path_buf()),
                        supervisor_command: None,
                        supervisor_owns: false,
                    },
                    None,
                    &config_a,
                    &access_a,
                )
            },
            |_prepared| {
                restarted = true;
                Ok(())
            },
            |_| {
                stopped = true;
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(
            outcome,
            ClaimResetOutcome {
                cleared: true,
                restarted: false,
            }
        );
        assert!(!restarted, "an unrelated daemon must not be restarted");
        assert!(!stopped, "an unrelated daemon must not be stopped");
        assert_eq!(
            crate::bridge::access::AccessList::load(&access_a).host(),
            None,
            "config A's Access List is reset"
        );
        assert_eq!(
            crate::bridge::access::AccessList::load(&access_b).host(),
            Some("ou_bob"),
            "config B's Access List is untouched"
        );
        let access = crate::bridge::access::Access::new(access_a);
        assert_eq!(
            access.decide(Some("ou_alice"), true, "hi"),
            crate::bridge::access::Decision::Deny(crate::bridge::access::DenyReason::Unclaimed)
        );
    }

    #[test]
    fn claim_reset_stops_a_config_mismatch_daemon_that_shares_the_access_file() {
        let root = tempfile::tempdir().unwrap();
        let config_a = root.path().join("a.toml");
        let config_b = root.path().join("b.toml");
        let shared = root.path().join("shared.json");
        let access = shared.to_string_lossy();
        std::fs::write(
            &config_a,
            format!("[feishu]\napp_id=\"a\"\napp_secret=\"s\"\n[bridge]\naccess_file={access:?}\n"),
        )
        .unwrap();
        std::fs::write(
            &config_b,
            format!("[feishu]\napp_id=\"b\"\napp_secret=\"s\"\n[bridge]\naccess_file={access:?}\n"),
        )
        .unwrap();
        let mut list = crate::bridge::access::AccessList::load(&shared);
        assert!(list.claim("ou_alice").unwrap());

        let mut observations = [None, Some(4242)].into_iter();
        let mut restarted = false;
        let mut stopped_pid = None;
        let outcome = claim_reset_at(
            &shared,
            || observations.next().flatten(),
            |pid| {
                prepare_claim_reset_restart_for(
                    pid,
                    RestartTarget {
                        argv: Some(vec![
                            "cola".to_string(),
                            "--config".to_string(),
                            config_b.to_string_lossy().into_owned(),
                        ]),
                        exe: None,
                        cwd: Some(root.path().to_path_buf()),
                        supervisor_command: None,
                        supervisor_owns: false,
                    },
                    None,
                    &config_a,
                    &shared,
                )
            },
            |_prepared| {
                restarted = true;
                Ok(())
            },
            |pid| {
                stopped_pid = Some(pid);
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(
            outcome,
            ClaimResetOutcome {
                cleared: true,
                restarted: false,
            }
        );
        assert!(
            !restarted,
            "a config-mismatch daemon must not be restarted under this config"
        );
        assert_eq!(
            stopped_pid,
            Some(4242),
            "a daemon sharing the Access List must be stopped after the reset"
        );
        assert_eq!(crate::bridge::access::AccessList::load(&shared).host(), None);
        let access = crate::bridge::access::Access::new(shared);
        assert_eq!(
            access.decide(Some("ou_alice"), true, "hi"),
            crate::bridge::access::Decision::Deny(crate::bridge::access::DenyReason::Unclaimed)
        );
    }

    #[test]
    fn claim_reset_stops_a_daemon_that_appears_when_restart_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("access.json");
        let mut list = crate::bridge::access::AccessList::load(&path);
        assert!(list.claim("ou_alice").unwrap());

        let mut observations = [None, Some(4242)].into_iter();
        let mut stopped_pid = None;
        let error = claim_reset_at(
            &path,
            || observations.next().flatten(),
            |_| Ok((path.clone(), ())),
            |()| Err(anyhow::anyhow!("late restart failed")),
            |pid| {
                stopped_pid = Some(pid);
                Ok(())
            },
        )
        .expect_err("a failed restart must not report success");

        assert_eq!(
            stopped_pid,
            Some(4242),
            "the appeared daemon must be stopped when its restart fails"
        );
        assert!(error.to_string().contains("late restart failed"), "got: {error}");
        assert_eq!(crate::bridge::access::AccessList::load(&path).host(), None);
        let access = crate::bridge::access::Access::new(path);
        assert_eq!(
            access.decide(Some("ou_alice"), true, "hi"),
            crate::bridge::access::Decision::Deny(crate::bridge::access::DenyReason::Unclaimed)
        );
    }

    /// The named-active-client regression (#872/#875): `cola status`/`doctor`
    /// must build their probe from the **active** Agent Client's effective
    /// settings, not the raw `[opencode]` table.
    #[test]
    fn status_targets_the_active_named_opencode_client() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cola.toml");
        std::fs::write(
            &path,
            r#"
[feishu]
app_id = "cli_test"
app_secret = "secret"

[bridge]
session_file = "sessions.json"
default_client = "ada"

[opencode]
url = "http://localhost:1111"
generation = "v1"
model = "base/model"

[clients.ada]
kind = "opencode"
url = "http://localhost:2222"
generation = "v2"
model = "ada/model"
"#,
        )
        .unwrap();

        let state = status::ConfigState::from_env(path.to_str());
        let cfg = state.cfg().expect("the config loads");
        let effective = state
            .effective_opencode()
            .expect("the active OpenCode settings fold");
        let backend = opencode_backend(cfg, &effective);
        let settings = backend.settings();

        assert_eq!(
            settings.url.as_deref(),
            Some("http://localhost:2222"),
            "the probe must target the active client's url, not [opencode]"
        );
        assert_eq!(
            settings.preferred_port(),
            Some(2222),
            "discovery's tiebreaker comes from the active client"
        );
        assert_eq!(settings.generation, crate::config::GenerationOverride::V2);
        assert_eq!(settings.model.as_deref(), Some("ada/model"));
        assert_eq!(
            state.effective_opencode().unwrap().generation,
            crate::config::GenerationOverride::V2,
            "the report's generation override follows the active client"
        );
    }

    /// Introspection stays lenient: a broken config or an unsupported kind
    /// yields no report, never an error.
    #[test]
    fn status_client_is_lenient_on_broken_or_unsupported_configs() {
        let dir = tempfile::tempdir().unwrap();

        let broken = dir.path().join("broken.toml");
        std::fs::write(&broken, "not = valid = toml").unwrap();
        let state = status::ConfigState::from_env(broken.to_str());
        assert!(status_client(&state).is_none());

        let codex = dir.path().join("codex.toml");
        std::fs::write(
            &codex,
            r#"
[feishu]
app_id = "cli_test"
app_secret = "secret"

[bridge]
default_client = "c"

[clients.c]
kind = "codex"
"#,
        )
        .unwrap();
        let state = status::ConfigState::from_env(codex.to_str());
        assert!(
            state.effective_opencode().is_none(),
            "a kind with no OpenCode server lifecycle reports nothing"
        );
    }

    /// A Codex Agent Client is constructible for introspection (ticket #883):
    /// `status`/`doctor` build the active adapter's lifecycle from its own
    /// settings, so the client-scoped rows are real rather than a config echo.
    #[test]
    fn status_client_builds_the_active_codex_client() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cola.toml");
        std::fs::write(
            &path,
            r#"
[feishu]
app_id = "cli_test"
app_secret = "secret"

[bridge]
default_client = "c"

[clients.c]
kind = "codex"
start_server = "never"
"#,
        )
        .unwrap();
        let state = status::ConfigState::from_env(path.to_str());
        let cfg = state.cfg().expect("the config loads");
        let environment = codex::discovery::Environment::at_home(dir.path().join("codex-home"));
        assert!(
            target_client_with_environment(cfg, "c", || Some(environment)).is_some(),
            "the active Codex client builds a lifecycle without the ambient CODEX_HOME"
        );
    }

    fn toml_quote(value: &str) -> String {
        let mut out = String::from("\"");
        for ch in value.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                _ => out.push(ch),
            }
        }
        out.push('"');
        out
    }

    fn write_boot_config(
        path: &std::path::Path,
        state_dir: &std::path::Path,
        default_client: Option<&str>,
        clients: &str,
    ) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(state_dir).unwrap();
        let sessions = state_dir.join("sessions.json");
        let access = state_dir.join("access.json");
        let mut bridge = format!(
            "session_file = {}\naccess_file = {}\n",
            toml_quote(&sessions.to_string_lossy()),
            toml_quote(&access.to_string_lossy())
        );
        if let Some(id) = default_client {
            bridge.push_str(&format!("default_client = {}\n", toml_quote(id)));
        }
        let content =
            format!("[feishu]\napp_id = \"a\"\napp_secret = \"b\"\n\n[bridge]\n{bridge}\n{clients}");
        std::fs::write(path, content).unwrap();
    }

    /// #1554: the daemon resolves the exact config path (`--config`, cwd
    /// `cola.toml`, or the home fallback) and carries it, with the boot-time
    /// active client id/kind, into the shared runtime state.
    #[tokio::test]
    async fn daemon_shared_state_carries_the_resolved_config_path_for_each_source() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("cwd");
        let home = dir.path().join("home");
        let explicit = dir.path().join("explicit").join("custom.toml");
        let cwd_config = cwd.join("cola.toml");
        let home_config = home.join(".cola").join("cola.toml");

        write_boot_config(
            &explicit,
            &dir.path().join("state-explicit"),
            Some("ada"),
            "[clients.ada]\nkind = \"opencode\"\nurl = \"http://localhost:2222\"\n",
        );
        write_boot_config(&cwd_config, &dir.path().join("state-cwd"), None, "");
        write_boot_config(&home_config, &dir.path().join("state-home"), None, "");

        let explicit_arg = explicit.to_string_lossy().into_owned();
        let resolved_explicit = match setup::decide_bare_entry(Some(&explicit_arg), &cwd, &home, false) {
            setup::BareDecision::Ready(path) => path,
            other => panic!("explicit config did not resolve ready: {other:?}"),
        };
        assert_eq!(resolved_explicit, explicit);
        let cfg = config::load(&resolved_explicit).unwrap();
        let (app, _platform) = crate::bridge::test_support::build_app_with_config_path(
            cfg,
            resolved_explicit.clone(),
            crate::bridge::test_support::MockBackend::new(Vec::new()),
        )
        .await;
        assert_eq!(app.config_path, explicit);
        assert_eq!(app.active_client_id, "ada");
        assert_eq!(app.active_client_kind, config::ClientKind::Opencode);
        let handles = app.command_handles();
        assert_eq!(handles.config_path, explicit);
        assert_eq!(handles.active_client_id, "ada");
        assert_eq!(handles.active_client_kind, config::ClientKind::Opencode);

        let resolved_cwd = match setup::decide_bare_entry(None, &cwd, &home, false) {
            setup::BareDecision::Ready(path) => path,
            other => panic!("cwd config did not resolve ready: {other:?}"),
        };
        assert_eq!(resolved_cwd, cwd_config);
        let cfg = config::load(&resolved_cwd).unwrap();
        let (app, _platform) = crate::bridge::test_support::build_app_with_config_path(
            cfg,
            resolved_cwd.clone(),
            crate::bridge::test_support::MockBackend::new(Vec::new()),
        )
        .await;
        assert_eq!(app.config_path, cwd_config);
        assert_eq!(app.active_client_id, config::DEFAULT_CLIENT_ID);
        assert_eq!(app.active_client_kind, config::ClientKind::Opencode);

        std::fs::remove_file(&cwd_config).unwrap();
        let resolved_home = match setup::decide_bare_entry(None, &cwd, &home, false) {
            setup::BareDecision::Ready(path) => path,
            other => panic!("home config did not resolve ready: {other:?}"),
        };
        assert_eq!(resolved_home, home_config);
        let cfg = config::load(&resolved_home).unwrap();
        let (app, _platform) = crate::bridge::test_support::build_app_with_config_path(
            cfg,
            resolved_home.clone(),
            crate::bridge::test_support::MockBackend::new(Vec::new()),
        )
        .await;
        assert_eq!(app.config_path, home_config);
        assert_eq!(app.active_client_id, config::DEFAULT_CLIENT_ID);
    }

    /// #1554: the composition root's target probe builds the explicit target
    /// Agent Client from a candidate config for either supported kind.
    #[test]
    fn composition_root_builds_the_target_probe_for_either_supported_kind() {
        let opencode: config::Config = toml::from_str(
            r#"
[feishu]
app_id = "a"
app_secret = "b"

[bridge]
default_client = "ada"

[clients.ada]
kind = "opencode"
url = "http://localhost:2222"
start_server = "never"
"#,
        )
        .unwrap();
        assert!(target_client(&opencode, "ada").is_some());
        assert!(
            target_client(&opencode, "other").is_none(),
            "a probe is built only for the candidate's active target"
        );

        let codex: config::Config = toml::from_str(
            r#"
[feishu]
app_id = "a"
app_secret = "b"

[bridge]
default_client = "c"

[clients.c]
kind = "codex"
start_server = "never"
"#,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let environment = codex::discovery::Environment::at_home(dir.path().join("codex-home"));
        assert!(target_client_with_environment(&codex, "c", || Some(environment.clone())).is_some());
        assert!(
            target_client_with_environment(&codex, "missing", || Some(environment)).is_none(),
            "a stale target id yields no probe"
        );
    }

    #[test]
    fn pid_alive_sees_own_process_as_alive() {
        assert!(pid_alive(std::process::id() as i32));
    }

    #[test]
    fn an_unbuildable_process_table_leaves_the_owner_verified() {
        // ADR-0005: a table that cannot be built proves nothing, so the owner
        // is never declared stale on a failed read (never reclaim a lock from
        // a process we cannot see). A PID absent from a table that *was* built
        // is still unreadable.
        assert!(identity_readable_in(Err(sysinfo::Error::Unsupported)));
        assert!(!identity_readable_in(Ok(None)));
    }

    #[test]
    fn pid_alive_missing_pid_is_dead() {
        // A far-out PID is almost certainly nonexistent on every platform.
        assert!(!pid_alive(i32::MAX - 1));
    }

    // PID 1 is the init process, always alive — but only assert this where
    // sysinfo reliably enumerates it (Windows exposes System Idle as PID 0/1
    // with restricted visibility, so the invariant doesn't hold there).
    #[test]
    #[cfg(unix)]
    fn pid_alive_sees_init_process_as_alive() {
        assert!(pid_alive(1));
    }

    /// The core restart bug: a zombie process's /proc entry persists until its
    /// parent reaps it, so the old `pid_alive` (mere /proc existence) treated a
    /// zombie as alive. A `/restart` child therefore refused to start while the
    /// old cola lingered as a zombie, and the new process never came up.
    /// Linux-only: relies on `/proc` and POSIX zombie semantics.
    #[test]
    #[cfg(target_os = "linux")]
    fn pid_alive_treats_zombie_as_dead() {
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .expect("spawn zombie child");
        let pid = child.id() as i32;
        // Let the child exit; we must NOT wait() yet, so it stays a zombie.
        std::thread::sleep(std::time::Duration::from_millis(300));
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).expect("zombie stat readable");
        let state = stat
            .rsplit(')')
            .next()
            .and_then(|s| s.trim_start().chars().next());
        assert_eq!(state, Some('Z'), "child should be a zombie: {stat}");
        assert!(!pid_alive(pid), "a zombie must not be considered alive");
        let _ = child.wait(); // reap
    }

    /// The exit-window variant of the restart bug (ADR-0021): between the
    /// kernel's `exit_mm()` (memory map torn down) and the task being marked a
    /// zombie (`TASK_DEAD`), `/proc/<pid>/status` still reads non-zombie while
    /// `/proc/<pid>/cmdline` and `/proc/<pid>/exe` are already gone. The old
    /// code saw that as "alive but not a cola process", refused to replace it,
    /// and the `/restart` child died with nothing left running. A lock owned by
    /// such a process must be reclaimable. Linux-only: relies on `/proc` and
    /// the kernel exit sequence.
    #[test]
    #[cfg(target_os = "linux")]
    fn lock_owner_in_exit_window_is_reclaimable() {
        let home = tempfile::tempdir().unwrap();
        let lock = home.path().join("cola.lock");
        let mut caught = false;
        for _ in 0..200 {
            // Child writes its own PID to the lock, then allocates a large
            // buffer (via dd) so exit_mm() takes long enough to observe, then
            // exits. Parent must NOT wait() until the loop finishes so the
            // child can't be reaped mid-observation.
            let mut child = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!(
                    "echo $$ > '{}'; dd if=/dev/zero of=/dev/null bs=16M count=1",
                    lock.display()
                ))
                .spawn()
                .expect("spawn exit-window child");
            let pid = child.id() as i32;
            for _ in 0..100_000 {
                if !pid_alive(pid) {
                    break; // died (or zombie) before the window was observed
                }
                if !identity_readable(pid) {
                    // Mid-exit: alive per status, identity already gone. The
                    // lock must be reclaimable and actually acquirable — the
                    // old code bailed here instead.
                    assert_eq!(
                        stale_lock_owner(&lock),
                        Some(pid),
                        "a lock owned by a mid-exit process must be reclaimable"
                    );
                    match SingletonLock::acquire_at(lock.clone()).unwrap() {
                        AcquireOutcome::Acquired(_held) => {}
                        AcquireOutcome::HeldByInstance { .. } => {
                            panic!("a lock owned by a mid-exit process must be acquired")
                        }
                    }
                    caught = true;
                    break;
                }
            }
            let _ = child.wait(); // reap
            if caught {
                break;
            }
        }
        assert!(
            caught,
            "never observed the kernel exit-window state (flaky environment?)"
        );
    }

    #[test]
    fn identity_readable_for_live_and_missing() {
        assert!(identity_readable(std::process::id() as i32));
        assert!(!identity_readable(i32::MAX - 1));
    }

    #[test]
    fn owner_functionally_alive_live_and_dead() {
        assert!(owner_functionally_alive(std::process::id() as i32));
        assert!(!owner_functionally_alive(i32::MAX - 1));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn singleton_lock_reclaimed_from_zombie_owner() {
        let home = tempfile::tempdir().unwrap();
        let lock = home.path().join("cola.lock");

        // Simulate the old cola: it acquires the lock and exits, leaving its
        // PID in the file as a zombie.
        let mut owner = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("echo $$ > '{}'; exit 0", lock.display()))
            .spawn()
            .expect("spawn lock owner");
        let owner_pid = owner.id() as i32;
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!pid_alive(owner_pid), "owner should be a zombie");

        // A new cola can now reclaim the lock instead of refusing to start:
        // the stale-owner check must see the zombie as dead.
        assert_eq!(
            stale_lock_owner(&lock),
            Some(owner_pid),
            "a lock owned by a zombie must be stale/reclaimable"
        );
        let _ = owner.wait(); // reap the zombie
    }

    #[test]
    fn singleton_lock_with_live_owner_is_not_stale() {
        let home = tempfile::tempdir().unwrap();
        let lock = home.path().join("cola.lock");
        std::fs::write(&lock, std::process::id().to_string()).unwrap();
        // Our own process is alive — the lock must NOT be reclaimable.
        assert_eq!(stale_lock_owner(&lock), None);
    }

    #[test]
    fn acquire_at_acquires_fresh_lock() {
        let home = tempfile::tempdir().unwrap();
        let lock = home.path().join("cola.lock");
        match SingletonLock::acquire_at(lock.clone()).unwrap() {
            AcquireOutcome::Acquired(_held) => {
                // Lock file now carries our PID. `_held` keeps the lock alive so
                // its Drop doesn't remove the file before we read it.
                let owner = std::fs::read_to_string(&lock).unwrap();
                assert_eq!(owner.trim(), std::process::id().to_string());
            }
            AcquireOutcome::HeldByInstance { .. } => panic!("fresh lock must be acquired"),
        }
    }

    #[test]
    fn acquire_at_reports_live_owner() {
        let home = tempfile::tempdir().unwrap();
        let lock = home.path().join("cola.lock");
        // Lock owned by OUR live PID (this test process).
        std::fs::write(&lock, std::process::id().to_string()).unwrap();
        match SingletonLock::acquire_at(lock).unwrap() {
            AcquireOutcome::Acquired(_) => panic!("live owner must not be reclaimable"),
            AcquireOutcome::HeldByInstance { pid } => {
                assert_eq!(pid, std::process::id() as i32);
            }
        }
    }

    #[test]
    fn acquire_at_refuses_a_malformed_lock() {
        // Regression: a lock whose content is not a PID used to spin the acquire
        // loop forever (`stale_lock_owner` cannot parse it, and the open keeps
        // failing with AlreadyExists). It must neither hang NOR be reclaimed —
        // reclaiming races a concurrent starter into a double acquisition — so
        // it fails closed with an actionable error.
        let home = tempfile::tempdir().unwrap();
        let lock = home.path().join("cola.lock");
        std::fs::write(&lock, "not a pid").unwrap();
        match SingletonLock::acquire_at(lock.clone()) {
            Ok(_) => panic!("a malformed lock must fail closed, not be acquired"),
            Err(e) => assert!(
                e.to_string().contains("无法解析"),
                "the error must explain the lock: {e}"
            ),
        }
        assert!(lock.exists(), "fail-closed must leave the file for the operator");
    }

    #[test]
    fn acquire_at_reclaims_stale_lock_and_acquires() {
        let home = tempfile::tempdir().unwrap();
        let lock = home.path().join("cola.lock");
        // A dead owner (PID far out of range) is stale and gets reclaimed.
        std::fs::write(&lock, i32::MAX.to_string()).unwrap();
        match SingletonLock::acquire_at(lock).unwrap() {
            AcquireOutcome::Acquired(_) => {}
            AcquireOutcome::HeldByInstance { .. } => panic!("stale lock must be reclaimed"),
        }
    }

    #[test]
    #[cfg(unix)]
    fn replace_instance_refuses_non_cola_process() {
        // A live `sh` is NOT a cola process — replacing it must refuse (never
        // kill an unrelated program that reused a stale lock PID).
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg("sleep 0.5")
            .spawn()
            .expect("spawn sh");
        let pid = child.id() as i32;
        // CI has caught a transient where a freshly spawned child read back as
        // the PARENT image (this cola test binary) under load. Wait for the
        // identity read to settle before asserting, so the check tests what it
        // means to: a child that is not cola.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while is_cola_process(pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(
            !is_cola_process(pid),
            "sh must not be considered a cola process: {:?}",
            process_identity(pid)
        );
        assert!(
            replace_instance(pid).is_err(),
            "must refuse to kill a non-cola PID"
        );
        assert!(pid_alive(pid), "the non-cola process must be left alive");
        let _ = child.wait();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn replace_instance_accepts_zombie_owner() {
        // The /restart incident: the old cola exits via `std::process::exit`
        // (no Drop, so the lock file survives) right after spawning its
        // replacement, lingering as a zombie until the launching shell reaps it.
        // The replacement's lock check can see the owner as "alive" a moment
        // before it tips into zombie; `replace_instance` must then treat the
        // owner as stale (nothing alive to kill) instead of refusing with
        // "not a cola process" — a zombie has no readable /proc/exe or cmdline.
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .expect("spawn zombie owner");
        let pid = child.id() as i32;
        // Let the child exit; we must NOT wait() yet, so it stays a zombie.
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!pid_alive(pid), "owner should be a zombie");
        assert!(
            !is_cola_process(pid),
            "a zombie must not look like a cola process"
        );
        replace_instance(pid).expect("a dead/zombie owner is stale and replaceable");
        let _ = child.wait(); // reap
    }

    #[test]
    fn is_cola_process_matches_own_binary() {
        // The test binary is named after the crate, so its own cmdline names
        // cola — the guard must recognise it (the takeover path depends on it).
        assert!(is_cola_process(std::process::id() as i32));
        assert!(!is_cola_process(i32::MAX - 1));
    }

    #[test]
    fn renamed_copy_of_own_binary_is_recognized_as_cola() {
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("assistant");
        std::fs::copy(std::env::current_exe().unwrap(), &copy).unwrap();
        assert!(executable_matches_own_binary(&copy));
        let other = dir.path().join("other");
        std::fs::write(&other, b"not the cola binary").unwrap();
        assert!(!executable_matches_own_binary(&other));
    }

    #[test]
    fn lock_state_at_distinguishes_absent_stale_and_held() {
        let home = tempfile::tempdir().unwrap();
        let lock = home.path().join("cola.lock");
        assert!(matches!(lock_state_at(&lock), LockState::Absent));

        // A dead PID is stale, not absent (the doctor must not false-pass it).
        std::fs::write(&lock, i32::MAX.to_string()).unwrap();
        assert!(matches!(lock_state_at(&lock), LockState::Stale(p) if p == i32::MAX));

        // Our own process is a live cola (the test binary is named after the
        // crate), so the lock reads as held.
        std::fs::write(&lock, std::process::id().to_string()).unwrap();
        assert!(matches!(lock_state_at(&lock), LockState::Held(p) if p == std::process::id() as i32));

        // A file that is not a PID is malformed: reclaimable by a start, but the
        // doctor must be able to tell it from a clean absence.
        std::fs::write(&lock, "not a pid").unwrap();
        assert!(matches!(lock_state_at(&lock), LockState::Malformed));
    }

    #[cfg(unix)]
    #[test]
    fn lock_state_at_reports_a_live_non_cola_owner_as_foreign() {
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg("sleep 5")
            .spawn()
            .expect("spawn sh");
        let home = tempfile::tempdir().unwrap();
        let lock = home.path().join("cola.lock");
        std::fs::write(&lock, child.id().to_string()).unwrap();
        // The child's identity may lag its spawn; retry until visible, like the
        // takeover tests do.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut seen = false;
        while std::time::Instant::now() < deadline {
            if matches!(lock_state_at(&lock), LockState::Foreign(_)) {
                seen = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = child.kill();
        let _ = child.wait();
        assert!(seen, "a live non-cola PID must read as Foreign");
    }

    #[test]
    fn report_restart_is_an_error_when_unconfirmed() {
        assert!(report_restart(true).is_ok());
        assert!(
            report_restart(false).is_err(),
            "an unverified restart must not exit 0"
        );
    }

    #[cfg(unix)]
    #[test]
    fn spawn_detached_runs_in_the_given_directory() {
        // The replacement must inherit the instance's cwd so a relative
        // `--config`/`./cola.toml` resolves as before.
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("where");
        let arg0 = dir.path().join("arg0");
        let pgrp = dir.path().join("pgrp");
        let pid = dir.path().join("pid");
        // `$0` is the first word after the `-c` script — i.e. the argument
        // `spawn_detached` appends — so this pins that the replacement carries
        // `--replace` (the takeover the restart relies on). `$$` and its process
        // group prove the child leads its OWN group: a Ctrl-C in the caller's
        // terminal must not reach it.
        let script = format!(
            "pwd > {}; printf '%s' \"$0\" > {}; printf '%s' \"$$\" > {}; \
             printf '%s' \"$(ps -o pgid= -p $$ | tr -d ' ')\" > {}",
            marker.display(),
            arg0.display(),
            pid.display(),
            pgrp.display()
        );
        spawn_detached("sh", &["-c".to_string(), script], Some(dir.path()), None).unwrap();
        let all = [&marker, &arg0, &pgrp, &pid];
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline && !all.iter().all(|p| p.exists()) {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let printed = std::fs::read_to_string(&marker).expect("child wrote its cwd");
        // `pwd` may resolve symlinks; compare canonical paths.
        assert_eq!(
            std::fs::canonicalize(printed.trim()).unwrap(),
            std::fs::canonicalize(dir.path()).unwrap()
        );
        assert_eq!(
            std::fs::read_to_string(&arg0).unwrap(),
            "--replace",
            "the detached replacement must carry --replace"
        );
        let child = std::fs::read_to_string(&pid).unwrap();
        let group = std::fs::read_to_string(&pgrp).unwrap();
        assert_eq!(
            group, child,
            "the replacement must lead its own process group (child {child}, pgrp {group})"
        );
    }

    #[cfg(unix)]
    #[test]
    fn spawn_detached_applies_the_daemons_home_override() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("home");
        let script = format!("printf '%s' \"$HOME\" > {}", out.display());
        spawn_detached(
            "sh",
            &["-c".to_string(), script],
            Some(dir.path()),
            Some(std::path::Path::new("/daemon/home")),
        )
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline && !out.exists() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(
            std::fs::read_to_string(&out).expect("child wrote its HOME"),
            "/daemon/home"
        );
    }

    #[test]
    fn restart_args_appends_replace_exactly_once() {
        let args = vec!["--config".to_string(), "x.toml".to_string()];
        assert_eq!(restart_args(&args), vec!["--config", "x.toml", "--replace"]);
        // Already carrying it: not duplicated.
        let with = vec!["--replace".to_string()];
        assert_eq!(restart_args(&with), vec!["--replace"]);
    }

    #[test]
    fn detached_spawn_flags_detach_the_successor_into_its_own_process_group() {
        let flags = windows_flags::detached_spawn_flags();
        assert_eq!(
            flags & windows_flags::DETACHED_PROCESS,
            windows_flags::DETACHED_PROCESS,
            "a detached restart must not stay attached to the caller's console"
        );
        assert_eq!(
            flags & windows_flags::CREATE_NEW_PROCESS_GROUP,
            windows_flags::CREATE_NEW_PROCESS_GROUP,
            "Ctrl-C in the caller's console must not reach the replacement"
        );
        assert_eq!(
            flags & windows_flags::CREATE_NO_WINDOW,
            0,
            "CREATE_NO_WINDOW is redundant when DETACHED_PROCESS already removes the console"
        );
    }

    /// A target with the same argv shape every direct-path test needs.
    fn restart_target(supervisor_owns: bool) -> RestartTarget {
        let argv0 = std::env::current_exe()
            .expect("the test binary has a path")
            .to_string_lossy()
            .into_owned();
        RestartTarget {
            argv: Some(vec![argv0, "--config".to_string()]),
            exe: None,
            cwd: None,
            supervisor_command: Some("systemctl --user restart cola.service".to_string()),
            supervisor_owns,
        }
    }

    #[test]
    fn a_supervisor_owned_instance_takes_the_supervisor_path() {
        match plan_restart(&restart_target(true)).expect("a supervisor-owned instance plans") {
            RestartPlan::Supervisor(cmd) => {
                assert_eq!(cmd, "systemctl --user restart cola.service")
            }
            RestartPlan::Direct(_) => {
                panic!("a systemd-owned instance must restart through the unit")
            }
        }
    }

    /// ADR-0021: restarting the unit while a manual instance holds the lock
    /// starts a process that cannot acquire it, which `Restart=on-failure`
    /// then crash-loops. #718's acceptance: this test fails if the ownership
    /// gate is dropped.
    #[test]
    fn a_non_supervisor_owned_instance_never_restarts_through_the_unit() {
        let plan = plan_restart(&restart_target(false)).expect("a manual instance plans");
        assert!(
            matches!(plan, RestartPlan::Direct(_)),
            "a non-supervisor-owned instance must take the direct path"
        );
    }

    #[test]
    fn the_direct_plan_forwards_the_instances_argv_and_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("cola");
        std::fs::write(&program, b"#!/bin/sh\n").unwrap();
        make_executable(&program);
        let target = RestartTarget {
            argv: Some(vec![
                program.to_string_lossy().into_owned(),
                "--config".to_string(),
                "x.toml".to_string(),
            ]),
            exe: None,
            cwd: Some(dir.path().to_path_buf()),
            supervisor_command: None,
            supervisor_owns: false,
        };
        let RestartPlan::Direct(direct) = plan_restart(&target).expect("the direct path plans") else {
            panic!("without a supervisor the direct path must be chosen");
        };
        assert_eq!(direct.program, program.to_string_lossy());
        assert_eq!(direct.argv, vec!["--config", "x.toml"]);
        assert_eq!(direct.cwd.as_deref(), Some(dir.path()));
        // The replacement is spawned with `--replace` so it may take the lock.
        assert_eq!(
            restart_args(&direct.argv),
            vec!["--config", "x.toml", "--replace"]
        );
    }

    #[test]
    fn the_direct_plan_prefers_the_live_executable_over_argv0() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("cola-live");
        std::fs::write(&exe, b"#!/bin/sh\n").unwrap();
        make_executable(&exe);
        let target = RestartTarget {
            argv: Some(vec!["cola-stale".to_string()]),
            exe: Some(exe.clone()),
            cwd: None,
            supervisor_command: None,
            supervisor_owns: false,
        };
        let RestartPlan::Direct(direct) = plan_restart(&target).expect("the direct path plans") else {
            panic!("without a supervisor the direct path must be chosen");
        };
        assert_eq!(direct.program, exe.to_string_lossy());
    }

    #[test]
    fn a_direct_plan_without_the_instances_argv_is_an_error() {
        let target = RestartTarget {
            argv: None,
            exe: None,
            cwd: None,
            supervisor_command: None,
            supervisor_owns: false,
        };
        assert!(
            plan_restart(&target).is_err(),
            "the direct path needs the instance's command line"
        );
    }

    #[test]
    fn spawnable_accepts_an_executable_file_and_rejects_a_missing_path() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cola");
        std::fs::write(&file, b"x").unwrap();
        make_executable(&file);
        assert!(spawnable(file.to_str().unwrap()));
        // A path with a separator that does not exist is not spawnable.
        assert!(!spawnable("/nonexistent/dir/cola"));
        assert!(!spawnable("./definitely-not-here"));
        // A bare name that no PATH entry resolves is not spawnable either.
        assert!(!spawnable("cola-definitely-not-on-path-xyz"));
    }

    #[cfg(unix)]
    #[test]
    fn spawnable_rejects_a_non_executable_file() {
        // A same-named file without an execute bit cannot be spawned.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cola");
        std::fs::write(&file, b"x").unwrap();
        assert!(!spawnable(file.to_str().unwrap()));
    }

    /// `chmod +x` where it exists; a no-op elsewhere.
    fn make_executable(path: &std::path::Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(path, perms).unwrap();
        }
        #[cfg(not(unix))]
        let _ = path;
    }

    #[test]
    fn parse_confirm_accepts_only_explicit_yes() {
        assert!(parse_confirm("y"));
        assert!(parse_confirm("Y"));
        assert!(parse_confirm("yes"));
        assert!(!parse_confirm(""));
        assert!(!parse_confirm("n"));
        assert!(!parse_confirm("N"));
        assert!(!parse_confirm("maybe"));
    }

    #[test]
    fn stop_without_a_lock_is_not_running() {
        let home = tempfile::tempdir().unwrap();
        let lock = home.path().join("cola.lock");
        assert_eq!(
            stop_running_cola_at(&lock, None, None).unwrap(),
            StopOutcome::NotRunning
        );
    }

    #[test]
    fn stop_without_a_live_holder_does_not_stop_the_companion_supervisor() {
        let home = tempfile::tempdir().unwrap();
        let lock = home.path().join("cola.lock");
        let stop_companion = std::cell::Cell::new(false);
        let outcome = stop::stop_running_cola_with(
            &lock,
            None,
            None,
            || {
                stop_companion.set(true);
                Ok(())
            },
            None,
        )
        .expect("no-holder stop");
        assert_eq!(outcome, StopOutcome::NotRunning);
        assert!(
            !stop_companion.get(),
            "cola stop must not kill a supervisor that has no live cola holder yet"
        );
    }

    #[test]
    fn a_declined_stop_does_not_run_companion_cleanup() {
        let home = tempfile::tempdir().unwrap();
        let lock = home.path().join("cola.lock");
        let stop_companion = std::cell::Cell::new(false);
        let outcome = stop::stop_running_cola_with(
            &lock,
            Some(77),
            Some(false),
            || {
                stop_companion.set(true);
                Ok(())
            },
            None,
        )
        .expect("declined stop");
        assert_eq!(outcome, StopOutcome::Declined);
        assert!(!stop_companion.get());
    }

    #[test]
    fn stop_with_an_observed_holder_runs_companion_cleanup() {
        let home = tempfile::tempdir().unwrap();
        let lock = home.path().join("cola.lock");
        let stop_companion = std::cell::Cell::new(false);
        let outcome = stop::stop_running_cola_with(
            &lock,
            Some(77),
            None,
            || {
                stop_companion.set(true);
                Ok(())
            },
            None,
        )
        .expect("observed stop");
        assert_eq!(outcome, StopOutcome::Stopped { pid: 77 });
        assert!(stop_companion.get());
    }

    #[test]
    fn a_stopped_observed_holder_is_reported_stopped_not_not_running() {
        assert_eq!(
            stop::resolve_stop_outcome(Some(77), StopOutcome::NotRunning),
            StopOutcome::Stopped { pid: 77 },
            "a companion stop may reap the observed lock holder before the PID path runs"
        );
        assert_eq!(
            stop::resolve_stop_outcome(None, StopOutcome::NotRunning),
            StopOutcome::NotRunning
        );
        assert_eq!(
            stop::resolve_stop_outcome(Some(77), StopOutcome::Declined),
            StopOutcome::Declined
        );
    }

    /// Spawn a fake cola instance and record its PID in `lock` the way a real
    /// instance would. The caller must reap the child.
    ///
    /// The fake is an `sh` symlink named `cola`, the same shape as the fake
    /// Codex TUI: the interpreter answers any argv[0], so the process is
    /// genuinely alive under the fake name, and it needs no external command to
    /// block on. Never alias a platform `sleep` instead — ubuntu-latest now
    /// ships uutils coreutils, whose multi-call binary dispatches on argv[0] and
    /// refuses a name it does not own ("Security violation: Requested utility
    /// `cola` does not match executable name"), so the "instance" exited the
    /// moment it exec'd and only the fork→exec window made the tests green
    /// (#995).
    ///
    /// The shell writes the lock itself (`echo $$ > "$1"`), so the lock's
    /// existence is also proof the fixture ran: a targeted sysinfo read can
    /// catch the child before exec, carrying the parent image, which a plain
    /// visibility wait cannot tell from the fixture.
    #[cfg(unix)]
    fn spawn_fake_cola(lock: &std::path::Path) -> std::process::Child {
        let link = lock.parent().unwrap().join("cola");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink("/bin/sh", &link).expect("symlink sh");
        let mut child = std::process::Command::new(&link)
            // `read` blocks on the piped stdin this test holds open, so the
            // shell is the fixture — no external `sleep` to fork (and none for
            // the platform to refuse), and dropping the `Child` closes the pipe
            // and lets it exit.
            .args(["-c", "echo $$ > \"$1\"; read _line"])
            // $0 and $1 for the script above: the shell's own name, then the
            // lock the fixture reports its pid in.
            .arg("sh")
            .arg(lock)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("spawn fake cola");
        // sysinfo may not have the just-spawned process in its table yet; wait
        // until the stop path can see it, like the identity settle waits above.
        wait_until_fake_cola_visible(lock, &mut child);
        child
    }

    /// Wait until the just-spawned fake instance has written its own PID into
    /// `lock` and the stop decision can see it, failing with the child's exit
    /// status when it never got that far.
    ///
    /// A targeted sysinfo refresh can transiently miss a fresh process on a
    /// loaded runner (llvm-cov on CI), so a silent deadline expiry would
    /// surface later as a misleading `NotRunning`. The other failure — a
    /// fixture that exits instead of running — is not a sysinfo problem at all
    /// (#995), so report its status rather than blaming the process table.
    #[cfg(unix)]
    fn wait_until_fake_cola_visible(lock: &std::path::Path, child: &mut std::process::Child) {
        let pid = child.id() as i32;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if running_daemon_pid_at(lock) == Some(pid) {
                return;
            }
            if let Some(status) = child.try_wait().expect("try_wait") {
                panic!(
                    "fake cola PID {pid} exited before it became visible ({status}); \
                     the fixture is gone (lock={:?}, pid_alive={}, \
                     is_cola_process={})",
                    std::fs::read_to_string(lock)
                        .ok()
                        .map(|recorded| recorded.trim().to_owned()),
                    pid_alive(pid),
                    is_cola_process(pid)
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!(
            "fake cola PID {pid} never became visible to sysinfo \
             (still running={}, pid_alive={}, is_cola_process={})",
            child.try_wait().expect("try_wait").is_none(),
            pid_alive(pid),
            is_cola_process(pid)
        );
    }

    /// Run the stop decision once it can see the fake instance. The decision's
    /// first step re-reads the same sysinfo state the visibility wait reads; a
    /// transient miss must not be mistaken for the behavior under test
    /// (`NotRunning`). Retry within the test's deadline — the `NotRunning`
    /// branch has no side effects to replay.
    #[cfg(unix)]
    fn stop_when_visible(
        lock: &std::path::Path,
        confirm: Option<bool>,
        supervisor: Option<&str>,
    ) -> StopOutcome {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let outcome = stop_running_cola_at(lock, confirm, supervisor).expect("stop decision");
            if outcome != StopOutcome::NotRunning || std::time::Instant::now() >= deadline {
                return outcome;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Wait until the fake instance exits, reaping it — a deterministic
    /// waitpid where a sysinfo liveness read could transiently miss.
    #[cfg(unix)]
    fn wait_for_exit(child: &mut std::process::Child, who: &str) -> std::process::ExitStatus {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                return status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{who} is still running after the deadline"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[test]
    fn declined_stop_leaves_the_instance_and_the_supervisor_alone() {
        let home = tempfile::tempdir().unwrap();
        let lock = home.path().join("cola.lock");
        let mut child = spawn_fake_cola(&lock);
        let marker = home.path().join("supervisor-ran");
        let supervisor = format!("touch {}", marker.display());
        assert_eq!(
            stop_when_visible(&lock, Some(false), Some(&supervisor)),
            StopOutcome::Declined
        );
        assert!(
            child.try_wait().unwrap().is_none(),
            "a declined stop must not kill the instance"
        );
        assert!(!marker.exists(), "a declined stop must not run the supervisor");
        let _ = child.kill();
        let _ = child.wait();
    }

    #[cfg(unix)]
    #[test]
    fn stop_runs_the_supervisor_and_terminates_the_holder() {
        let home = tempfile::tempdir().unwrap();
        let lock = home.path().join("cola.lock");
        let mut child = spawn_fake_cola(&lock);
        let marker = home.path().join("supervisor-ran");
        let supervisor = format!("touch {}", marker.display());
        assert_eq!(
            stop_when_visible(&lock, None, Some(&supervisor)),
            StopOutcome::Stopped {
                pid: child.id() as i32
            }
        );
        assert!(marker.exists(), "the supervisor stop command must run");
        let status = wait_for_exit(&mut child, "the lock holder");
        assert!(!status.success(), "the lock holder must be terminated");
    }

    #[cfg(unix)]
    #[test]
    fn stop_falls_back_to_the_pid_when_the_supervisor_command_fails() {
        let home = tempfile::tempdir().unwrap();
        let lock = home.path().join("cola.lock");
        let mut child = spawn_fake_cola(&lock);
        assert_eq!(
            stop_when_visible(&lock, None, Some("false")),
            StopOutcome::Stopped {
                pid: child.id() as i32
            }
        );
        let status = wait_for_exit(&mut child, "the lock holder");
        assert!(
            !status.success(),
            "a failed supervisor command must fall back to the PID path"
        );
    }

    /// A fixture that never ran must be reported by its own exit status, not as
    /// a sysinfo miss: the refusal that broke #995 exits within milliseconds, so
    /// a silent deadline made the log read as "the process table lost the
    /// process" and sent the diagnosis to the wrong place.
    #[cfg(unix)]
    #[test]
    #[should_panic(expected = "exited before it became visible")]
    fn an_exited_fake_cola_is_reported_by_its_exit_status() {
        let home = tempfile::tempdir().unwrap();
        let lock = home.path().join("cola.lock");
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 1"])
            .spawn()
            .expect("spawn the stand-in");
        let status = wait_for_exit(&mut child, "the stand-in");
        assert_eq!(status.code(), Some(1));
        // No lock: the refused fixture never got as far as writing one.
        wait_until_fake_cola_visible(&lock, &mut child);
    }

    #[test]
    fn stop_without_a_live_holder_does_not_touch_the_supervisor() {
        // Scope boundary (ADR-0039) for `cola stop`: "running" is the live lock
        // holder, so a bare no-op (or a supervised crash loop) must not shell
        // out to the supervisor. `autostart disable` widens this deliberately —
        // see the `stop_supervised_without_holder_at` tests below.
        let home = tempfile::tempdir().unwrap();
        let lock = home.path().join("cola.lock");
        let marker = home.path().join("supervisor-ran");
        let supervisor = format!("touch {}", marker.display());
        assert_eq!(
            stop_running_cola_at(&lock, None, Some(&supervisor)).unwrap(),
            StopOutcome::NotRunning
        );
        assert!(!marker.exists(), "no live holder means no supervisor call");
    }

    #[cfg(unix)]
    #[test]
    fn disable_stop_reaches_an_active_supervisor_without_a_holder() {
        // The startup/crash-loop window: a unit can be activating before it
        // ever writes the lock, so the holder gate must not suppress the stop.
        // unix-only: `run_supervisor_command` shells out via `sh -c`.
        let home = tempfile::tempdir().unwrap();
        let lock = home.path().join("cola.lock");
        let marker = home.path().join("supervisor-ran");
        let supervisor = format!("touch {}", marker.display());
        assert!(stop_supervised_without_holder_at(&lock, Some(&supervisor), true).unwrap());
        assert!(
            marker.exists(),
            "an active unit must be stopped through the supervisor"
        );
    }

    #[test]
    fn disable_stop_skips_an_inactive_supervisor() {
        let home = tempfile::tempdir().unwrap();
        let lock = home.path().join("cola.lock");
        let marker = home.path().join("supervisor-ran");
        let supervisor = format!("touch {}", marker.display());
        assert!(!stop_supervised_without_holder_at(&lock, Some(&supervisor), false).unwrap());
        assert!(!marker.exists(), "an inactive unit needs no supervisor call");
    }

    #[test]
    fn disable_stop_without_a_registration_is_a_no_op() {
        let home = tempfile::tempdir().unwrap();
        let lock = home.path().join("cola.lock");
        assert!(!stop_supervised_without_holder_at(&lock, None, true).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn disable_stop_leaves_a_live_holder_to_the_lock_path() {
        let home = tempfile::tempdir().unwrap();
        let lock = home.path().join("cola.lock");
        let mut child = spawn_fake_cola(&lock);
        let marker = home.path().join("supervisor-ran");
        let supervisor = format!("touch {}", marker.display());
        assert!(!stop_supervised_without_holder_at(&lock, Some(&supervisor), true).unwrap());
        assert!(
            !marker.exists(),
            "the holder path owns the supervisor stop, so it must not run here"
        );
        assert!(pid_alive(child.id() as i32));
        let _ = child.kill();
        let _ = child.wait();
    }

    #[cfg(unix)]
    #[test]
    fn disable_stop_surfaces_a_failing_supervisor_command() {
        // disable unregisters anyway (the caller's primary act) and reports the
        // failure with a non-zero exit; here the error must reach the caller.
        // unix-only: `run_supervisor_command` shells out via `sh -c`.
        let home = tempfile::tempdir().unwrap();
        let lock = home.path().join("cola.lock");
        assert!(stop_supervised_without_holder_at(&lock, Some("false"), true).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn stop_treats_a_non_cola_lock_owner_as_not_running() {
        let home = tempfile::tempdir().unwrap();
        let lock = home.path().join("cola.lock");
        // A live `sleep` (argv[0] carries no "cola") is a stale lock PID that
        // process reuse handed to another program, not an instance. Wait for
        // its identity to settle (as the replace_instance test does) so the
        // assertion tests what it means to.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id() as i32;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while is_cola_process(pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(!is_cola_process(pid), "sleep must not look like cola");
        std::fs::write(&lock, pid.to_string()).unwrap();
        assert_eq!(
            stop_running_cola_at(&lock, None, None).unwrap(),
            StopOutcome::NotRunning
        );
        assert!(pid_alive(pid), "a non-cola PID must be left alone");
        let _ = child.kill();
        let _ = child.wait();
    }

    /// ADR-0090 §5: resolution accepts a `codex` Agent Client, and ticket #879
    /// gives this build a Codex `Backend`, so startup accepts it instead of
    /// pretending the legacy OpenCode settings were chosen.
    #[test]
    fn an_active_codex_client_passes_the_startup_gate() {
        let mut cfg: config::Config = toml::from_str(
            "[feishu]\napp_id = \"cli_test\"\napp_secret = \"secret\"\n\
             [bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\n",
        )
        .unwrap();
        let active = cfg.resolve_active_client().unwrap();
        assert_eq!(active.kind, config::ClientKind::Codex);

        require_supported_client(&active).expect("the codex adapter is constructed by this build");
    }

    #[test]
    fn the_default_opencode_client_passes_the_startup_gate() {
        let mut cfg: config::Config =
            toml::from_str("[feishu]\napp_id = \"cli_test\"\napp_secret = \"secret\"\n").unwrap();
        let active = cfg.resolve_active_client().unwrap();
        require_supported_client(&active).unwrap();
    }
}
