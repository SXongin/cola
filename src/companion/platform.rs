//! Operating-system edges the companion owns: user environment for the
//! Desktop transport, codex process topology, and hidden process spawning.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::Serialize;
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

use super::state::Mode;

#[cfg(any(windows, target_os = "macos", test))]
const QUERY_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(windows)]
const ENV_WRITE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum HostPlatform {
    Windows,
    Macos,
    Linux,
    Other,
}

impl HostPlatform {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Windows => "Windows",
            Self::Macos => "macOS",
            Self::Linux => "Linux",
            Self::Other => "当前平台",
        }
    }

    /// Whether this platform has a supported ChatGPT Desktop topology. Linux
    /// and other platforms have no official Desktop client; they share the
    /// Codex app-server daemon directly over its AF_UNIX control socket.
    pub(crate) fn supports_desktop(self) -> bool {
        matches!(self, Self::Windows | Self::Macos)
    }

    /// Whether Desktop attaches through the loopback WebSocket bridge. Only
    /// Windows needs the bridge; macOS attaches to the daemon control socket
    /// directly with `CODEX_APP_SERVER_USE_LOCAL_DAEMON=1`.
    pub(crate) fn uses_bridge(self) -> bool {
        matches!(self, Self::Windows)
    }
}

pub(crate) fn host_platform() -> HostPlatform {
    if cfg!(windows) {
        HostPlatform::Windows
    } else if cfg!(target_os = "macos") {
        HostPlatform::Macos
    } else if cfg!(target_os = "linux") {
        HostPlatform::Linux
    } else {
        HostPlatform::Other
    }
}

/// Why `cola companion desktop` cannot launch Desktop on this platform.
pub(crate) fn desktop_launch_unsupported_message(platform: HostPlatform) -> String {
    match platform {
        HostPlatform::Linux => "`cola companion desktop` 不支持 Linux：Linux 没有官方 ChatGPT \
            Desktop，共享 Codex daemon 直接使用 AF_UNIX 控制套接字。直接运行 `codex`（已运行 \
            daemon 时自动连接），或使用 `codex --remote unix://<control socket>`"
            .to_string(),
        HostPlatform::Macos | HostPlatform::Windows | HostPlatform::Other => format!(
            "`cola companion desktop` 当前仅支持 Windows/macOS Desktop 拓扑；{} 不支持 ChatGPT \
             Desktop，直接使用 Codex CLI/TUI 连接共享 daemon",
            platform.label()
        ),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EnvAction {
    Set { name: &'static str, value: String },
    Unset { name: &'static str },
    Unsupported,
}

/// The Desktop transport variable for a platform and mode. Windows points
/// Desktop at the loopback bridge; macOS enables the bundle's direct
/// local-daemon branch; other platforms are not managed.
pub(crate) fn env_action_for(platform: HostPlatform, mode: Mode, port: u16) -> EnvAction {
    match (platform, mode) {
        (HostPlatform::Windows, Mode::Shared) => EnvAction::Set {
            name: "CODEX_APP_SERVER_WS_URL",
            value: super::bridge::shared_url(port),
        },
        (HostPlatform::Windows, Mode::Standalone) => EnvAction::Unset {
            name: "CODEX_APP_SERVER_WS_URL",
        },
        (HostPlatform::Macos, Mode::Shared) => EnvAction::Set {
            name: "CODEX_APP_SERVER_USE_LOCAL_DAEMON",
            value: "1".to_string(),
        },
        (HostPlatform::Macos, Mode::Standalone) => EnvAction::Unset {
            name: "CODEX_APP_SERVER_USE_LOCAL_DAEMON",
        },
        (HostPlatform::Linux | HostPlatform::Other, _) => EnvAction::Unsupported,
    }
}

pub(crate) fn env_action(mode: Mode, port: u16) -> EnvAction {
    env_action_for(host_platform(), mode, port)
}

/// The env action the supervisor should enforce now. Shared mode points
/// Desktop at the bridge only when both the daemon and the companion-owned
/// bridge are actually ready; otherwise it clears the shared variable so a
/// stale URL can never aim Desktop at a foreign or dead listener.
pub(crate) fn effective_env_action_for(
    platform: HostPlatform,
    mode: Mode,
    port: u16,
    services_ready: bool,
) -> EnvAction {
    if mode == Mode::Shared && !services_ready {
        env_action_for(platform, Mode::Standalone, port)
    } else {
        env_action_for(platform, mode, port)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
pub(crate) enum EnvObservation {
    Value(String),
    Absent,
    Unavailable(String),
    Unsupported,
}

pub(crate) fn read_managed_env(action: &EnvAction) -> EnvObservation {
    match action {
        EnvAction::Unsupported => EnvObservation::Unsupported,
        EnvAction::Set { name, .. } | EnvAction::Unset { name } => {
            #[cfg(windows)]
            {
                windows_read_env(name)
            }
            #[cfg(target_os = "macos")]
            {
                macos_read_env(name)
            }
            #[cfg(not(any(windows, target_os = "macos")))]
            {
                let _ = name;
                EnvObservation::Unsupported
            }
        }
    }
}

pub(crate) fn apply_env(action: &EnvAction) -> anyhow::Result<()> {
    match action {
        EnvAction::Unsupported => Ok(()),
        EnvAction::Set { name, value } => {
            #[cfg(windows)]
            {
                windows_set_env(name, value)
            }
            #[cfg(target_os = "macos")]
            {
                macos_set_env(name, value)
            }
            #[cfg(not(any(windows, target_os = "macos")))]
            {
                let _ = (name, value);
                Ok(())
            }
        }
        EnvAction::Unset { name } => {
            #[cfg(windows)]
            {
                windows_unset_env(name)
            }
            #[cfg(target_os = "macos")]
            {
                macos_unset_env(name)
            }
            #[cfg(not(any(windows, target_os = "macos")))]
            {
                let _ = name;
                Ok(())
            }
        }
    }
}

#[cfg(any(windows, test))]
fn parse_reg_sz(output: &str) -> Option<String> {
    for line in output.lines() {
        for marker in ["REG_EXPAND_SZ", "REG_SZ"] {
            if let Some((_, value)) = line.split_once(marker) {
                return Some(value.trim().to_string());
            }
        }
    }
    None
}

#[cfg(windows)]
fn windows_read_env(name: &str) -> EnvObservation {
    let key = r"HKCU\Environment";
    let Some(output) =
        crate::process::output_with_deadline("reg", &["query", key, "/v", name], QUERY_TIMEOUT)
    else {
        return EnvObservation::Unavailable("`reg query` timed out or could not run".to_string());
    };
    if !output.status.success() {
        return EnvObservation::Absent;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    match parse_reg_sz(&text) {
        Some(value) if value.is_empty() => EnvObservation::Absent,
        Some(value) => EnvObservation::Value(value),
        None => EnvObservation::Unavailable("`reg query` printed no REG_SZ value".to_string()),
    }
}

#[cfg(windows)]
fn windows_set_env(name: &str, value: &str) -> anyhow::Result<()> {
    let script = format!(
        "[Environment]::SetEnvironmentVariable('{}', '{}', 'User')",
        name.replace('\'', "''"),
        value.replace('\'', "''")
    );
    run_powershell(&["-NoProfile", "-NonInteractive", "-Command", &script])
}

#[cfg(windows)]
fn windows_unset_env(name: &str) -> anyhow::Result<()> {
    let script = format!(
        "[Environment]::SetEnvironmentVariable('{}', $null, 'User')",
        name.replace('\'', "''")
    );
    run_powershell(&["-NoProfile", "-NonInteractive", "-Command", &script])
}

#[cfg(windows)]
fn run_powershell(args: &[&str]) -> anyhow::Result<()> {
    for program in ["powershell.exe", "pwsh.exe"] {
        if let Some(output) = crate::process::output_with_deadline(program, args, ENV_WRITE_TIMEOUT) {
            anyhow::ensure!(
                output.status.success(),
                "`{program}` failed to update the user environment"
            );
            return Ok(());
        }
    }
    anyhow::bail!("neither powershell.exe nor pwsh.exe could update the user environment")
}

#[cfg(target_os = "macos")]
fn macos_read_env(name: &str) -> EnvObservation {
    let Some(output) = crate::process::output_with_deadline("launchctl", &["getenv", name], QUERY_TIMEOUT)
    else {
        return EnvObservation::Unavailable("`launchctl getenv` timed out or could not run".to_string());
    };
    if !output.status.success() {
        return EnvObservation::Absent;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if value.is_empty() {
        EnvObservation::Absent
    } else {
        EnvObservation::Value(value)
    }
}

#[cfg(target_os = "macos")]
fn macos_set_env(name: &str, value: &str) -> anyhow::Result<()> {
    let output = crate::process::output_with_deadline("launchctl", &["setenv", name, value], QUERY_TIMEOUT)
        .ok_or_else(|| anyhow::anyhow!("`launchctl setenv` timed out or could not run"))?;
    anyhow::ensure!(output.status.success(), "`launchctl setenv` failed");
    Ok(())
}

#[cfg(target_os = "macos")]
fn macos_unset_env(name: &str) -> anyhow::Result<()> {
    let output = crate::process::output_with_deadline("launchctl", &["unsetenv", name], QUERY_TIMEOUT)
        .ok_or_else(|| anyhow::anyhow!("`launchctl unsetenv` timed out or could not run"))?;
    anyhow::ensure!(output.status.success(), "`launchctl unsetenv` failed");
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProcessView {
    pub pid: i32,
    pub parent: Option<i32>,
    pub start_time: u64,
    pub name: String,
    pub exe: Option<PathBuf>,
    pub cmd: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct DesktopProcess {
    pub pid: i32,
    pub name: String,
    pub exe: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct EmbeddedChild {
    pub pid: i32,
    pub parent: i32,
    pub cmd: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct DesktopTopology {
    pub processes: Vec<DesktopProcess>,
    pub embedded: Vec<EmbeddedChild>,
    pub connections: Option<Vec<i32>>,
    pub attached: Option<bool>,
}

pub(crate) fn desktop_topology(port: u16, daemon_socket: Option<&Path>) -> DesktopTopology {
    let processes = process_views();
    let connections = desktop_connection_pids(port, &processes, daemon_socket);
    desktop_topology_from(&processes, connections)
}

fn desktop_connection_pids(
    port: u16,
    processes: &[ProcessView],
    daemon_socket: Option<&Path>,
) -> Option<Vec<i32>> {
    #[cfg(windows)]
    {
        let _ = (processes, daemon_socket);
        bridge_connection_pids(port)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = port;
        let socket = daemon_socket?;
        let desktop_pids: Vec<i32> = processes
            .iter()
            .filter(|process| is_chatgpt_process(process))
            .map(|process| process.pid)
            .collect();
        if desktop_pids.is_empty() {
            return Some(Vec::new());
        }
        macos_socket_connection_pids(socket, &desktop_pids)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (port, processes, daemon_socket);
        None
    }
}

/// Pure projection of the process table and bridge connections, so Desktop
/// classification is tested without spawning real apps.
pub(crate) fn desktop_topology_from(
    processes: &[ProcessView],
    connections: Option<Vec<i32>>,
) -> DesktopTopology {
    let desktop: Vec<&ProcessView> = processes
        .iter()
        .filter(|process| is_chatgpt_process(process))
        .collect();
    let desktop_pids: HashSet<i32> = desktop.iter().map(|process| process.pid).collect();
    let by_pid: std::collections::HashMap<i32, &ProcessView> =
        processes.iter().map(|process| (process.pid, process)).collect();
    let mut embedded: Vec<EmbeddedChild> = processes
        .iter()
        .filter(|process| is_embedded_codex(process, &desktop_pids, &by_pid))
        .map(|process| EmbeddedChild {
            pid: process.pid,
            parent: process.parent.unwrap_or_default(),
            cmd: process.cmd.join(" "),
        })
        .collect();
    embedded.sort_by_key(|child| child.pid);
    let connections = connections.map(|mut pids| {
        pids.sort_unstable();
        pids.dedup();
        pids
    });
    let attached = connections.as_ref().and_then(|pids| {
        if desktop.is_empty() {
            None
        } else {
            Some(pids.iter().any(|pid| desktop_pids.contains(pid)))
        }
    });
    let mut processes: Vec<DesktopProcess> = desktop
        .into_iter()
        .map(|process| DesktopProcess {
            pid: process.pid,
            name: process.name.clone(),
            exe: process.exe.as_ref().map(|path| path.display().to_string()),
        })
        .collect();
    processes.sort_by_key(|process| process.pid);
    DesktopTopology {
        processes,
        embedded,
        connections,
        attached,
    }
}

fn process_views() -> Vec<ProcessView> {
    let Ok(mut system) = System::new() else {
        return Vec::new();
    };
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .without_tasks()
            .with_cmd(UpdateKind::Always)
            .with_exe(UpdateKind::Always),
    );
    system
        .processes()
        .values()
        .map(|process| ProcessView {
            pid: process.pid().as_u32() as i32,
            parent: process.parent().map(|parent| parent.as_u32() as i32),
            start_time: process.start_time(),
            name: process.name().to_string_lossy().into_owned(),
            exe: process.exe().map(Path::to_path_buf),
            cmd: process
                .cmd()
                .iter()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect(),
        })
        .collect()
}

fn is_chatgpt_process(process: &ProcessView) -> bool {
    let name = process.name.to_ascii_lowercase();
    if name.starts_with("chatgpt") {
        return true;
    }
    process.exe.as_ref().is_some_and(|exe| {
        exe.file_name()
            .map(|name| name.to_string_lossy().to_ascii_lowercase().starts_with("chatgpt"))
            .unwrap_or(false)
    })
}

fn is_embedded_codex(
    process: &ProcessView,
    desktop_pids: &HashSet<i32>,
    by_pid: &std::collections::HashMap<i32, &ProcessView>,
) -> bool {
    if !is_embedded_server_command(&process.cmd) {
        return false;
    }
    let binary = process
        .exe
        .as_ref()
        .map(|exe| exe.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_else(|| process.name.to_ascii_lowercase());
    if !binary.contains("codex")
        && !process
            .cmd
            .iter()
            .any(|arg| arg.to_ascii_lowercase().contains("codex"))
    {
        return false;
    }
    let mut child = process;
    for _ in 0..8 {
        let Some(pid) = child.parent else {
            return false;
        };
        let Some(parent) = by_pid.get(&pid).copied() else {
            return false;
        };
        if parent.start_time > child.start_time {
            return false;
        }
        if desktop_pids.contains(&pid) {
            return true;
        }
        child = parent;
    }
    false
}

fn is_embedded_server_command(cmd: &[String]) -> bool {
    let Some(app_server) = cmd.iter().position(|arg| arg.eq_ignore_ascii_case("app-server")) else {
        return false;
    };
    cmd[app_server + 1..].iter().all(|arg| {
        let arg = arg.to_ascii_lowercase();
        !matches!(
            arg.as_str(),
            "proxy"
                | "daemon"
                | "generate-ts"
                | "generate-json-schema"
                | "help"
                | "--sock"
                | "--managed-daemon"
        ) && !arg.starts_with("--sock=")
    })
}

#[cfg(any(windows, test))]
fn endpoint_port(address: &str) -> Option<u16> {
    address.rsplit_once(':')?.1.parse().ok()
}

#[cfg(any(windows, test))]
fn endpoint_host(address: &str) -> &str {
    address.rsplit_once(':').map(|(host, _)| host).unwrap_or(address)
}

#[cfg(any(windows, test))]
fn parse_netstat_established(output: &str, port: u16) -> Vec<i32> {
    let mut pids = Vec::new();
    for line in output.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 5 || !fields[0].to_ascii_lowercase().starts_with("tcp") {
            continue;
        }
        let local = fields[1];
        let foreign = fields[2];
        let state = fields[3];
        if !state.eq_ignore_ascii_case("ESTABLISHED") {
            continue;
        }
        let touches = endpoint_port(local) == Some(port) || endpoint_port(foreign) == Some(port);
        if !touches {
            continue;
        }
        if let Ok(pid) = fields[fields.len() - 1].parse::<i32>()
            && pid > 0
        {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    pids.dedup();
    pids
}

#[cfg(any(windows, test))]
fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    trimmed == "::1" || trimmed.starts_with("127.")
}

#[cfg(any(windows, test))]
fn parse_netstat_exposed(output: &str, port: u16) -> bool {
    for line in output.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 4 || !fields[0].to_ascii_lowercase().starts_with("tcp") {
            continue;
        }
        if endpoint_port(fields[1]) != Some(port) {
            continue;
        }
        let state = fields[3];
        if !state.eq_ignore_ascii_case("LISTENING") {
            continue;
        }
        let host = endpoint_host(fields[1]);
        if !is_loopback_host(host) {
            return true;
        }
    }
    false
}

#[cfg(windows)]
fn netstat_tcp() -> Option<String> {
    let output = crate::process::output_with_deadline("netstat", &["-ano"], QUERY_TIMEOUT)?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(any(windows, test))]
fn parse_netstat_listening(output: &str, port: u16) -> Vec<i32> {
    let mut pids = Vec::new();
    for line in output.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 5 || !fields[0].to_ascii_lowercase().starts_with("tcp") {
            continue;
        }
        if endpoint_port(fields[1]) != Some(port) || !fields[3].eq_ignore_ascii_case("LISTENING") {
            continue;
        }
        if let Ok(pid) = fields[fields.len() - 1].parse::<i32>()
            && pid > 0
        {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    pids.dedup();
    pids
}

#[cfg(windows)]
fn listening_pids(port: u16) -> Option<Vec<i32>> {
    Some(parse_netstat_listening(&netstat_tcp()?, port))
}

#[cfg(not(windows))]
fn listening_pids(_port: u16) -> Option<Vec<i32>> {
    None
}

#[cfg(any(windows, test))]
fn parse_netstat_peer_pid(output: &str, listen_port: u16, peer_port: u16) -> Option<i32> {
    for line in output.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 5 || !fields[0].to_ascii_lowercase().starts_with("tcp") {
            continue;
        }
        if !fields[3].eq_ignore_ascii_case("ESTABLISHED")
            || endpoint_port(fields[1]) != Some(peer_port)
            || endpoint_port(fields[2]) != Some(listen_port)
        {
            continue;
        }
        if let Ok(pid) = fields[fields.len() - 1].parse::<i32>()
            && pid > 0
        {
            return Some(pid);
        }
    }
    None
}

#[cfg(windows)]
fn connection_peer_pid(listen_port: u16, peer_port: u16) -> Option<i32> {
    parse_netstat_peer_pid(&netstat_tcp()?, listen_port, peer_port)
}

/// Whether the loopback client on `peer_port` belongs to the current user.
/// Windows exposes the owning PID through netstat; the retry covers the tiny
/// window between `accept` and the TCP table reporting the established row.
/// Other platforms accept (the loopback implementation has no shared-host
/// user boundary target in this phase).
pub(crate) fn peer_is_current_user(listen_port: u16, peer_port: u16) -> bool {
    #[cfg(windows)]
    {
        for _ in 0..5 {
            if let Some(pid) = connection_peer_pid(listen_port, peer_port) {
                return crate::process::same_user(pid);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }
    #[cfg(not(windows))]
    {
        let _ = (listen_port, peer_port);
        true
    }
}

/// macOS has no bridge: Desktop attaches straight to the daemon control
/// socket. Use `lsof` (the same kernel-address pairing as the CLI prover) to
/// list which Desktop PIDs hold a live connection to that socket.
#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn macos_socket_connection_pids(socket: &Path, pids: &[i32]) -> Option<Vec<i32>> {
    let spellings = crate::codex::discovery::daemon_socket_spellings(socket);
    let daemon_output = lsof_output(&["-U"])?;
    let mut clients = Vec::new();
    for pid in pids {
        let pid_arg = pid.to_string();
        let output = lsof_output(&["-U", "-a", "-p", &pid_arg])?;
        clients.push((*pid, output));
    }
    Some(lsof_connection_pids(&daemon_output, &clients, &spellings))
}

/// Pure lsof pairing: which candidate PIDs' peer addresses include a socket
/// bound to one of the daemon path's spellings.
#[cfg(any(target_os = "macos", test))]
fn lsof_connection_pids(daemon_output: &str, clients: &[(i32, String)], spellings: &[String]) -> Vec<i32> {
    let daemon_addresses = crate::codex::discovery::lsof_daemon_addresses(daemon_output, spellings);
    if daemon_addresses.is_empty() {
        return Vec::new();
    }
    clients
        .iter()
        .filter(|(_, output)| {
            crate::codex::discovery::lsof_peer_addresses(output)
                .iter()
                .any(|peer| daemon_addresses.contains(peer))
        })
        .map(|(pid, _)| *pid)
        .collect()
}

#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn lsof_output(args: &[&str]) -> Option<String> {
    lsof_output_with(&["lsof", "/usr/sbin/lsof", "/usr/bin/lsof"], args)
}

#[cfg(any(target_os = "macos", test))]
fn lsof_output_with(programs: &[&str], args: &[&str]) -> Option<String> {
    for program in programs {
        let Some(output) = crate::process::output_with_stderr_with_deadline(program, args, QUERY_TIMEOUT)
        else {
            continue;
        };
        if let Some(text) = interpret_lsof_output(output.status.code(), &output.stdout, &output.stderr) {
            return Some(text);
        }
    }
    None
}

#[cfg(any(target_os = "macos", test))]
fn interpret_lsof_output(code: Option<i32>, stdout: &[u8], stderr: &[u8]) -> Option<String> {
    if code == Some(0) {
        return Some(String::from_utf8_lossy(stdout).into_owned());
    }
    let silent_no_match = code == Some(1)
        && stdout.iter().all(u8::is_ascii_whitespace)
        && stderr.iter().all(u8::is_ascii_whitespace);
    silent_no_match.then(String::new)
}

#[cfg(windows)]
fn bridge_connection_pids(port: u16) -> Option<Vec<i32>> {
    Some(parse_netstat_established(&netstat_tcp()?, port))
}

/// Whether a listener is bound beyond loopback on `port`, when the platform
/// exposes a query for it (`None` = unknown).
#[cfg(windows)]
pub(crate) fn exposes_beyond_loopback(port: u16) -> Option<bool> {
    Some(parse_netstat_exposed(&netstat_tcp()?, port))
}

#[cfg(not(windows))]
pub(crate) fn exposes_beyond_loopback(_port: u16) -> Option<bool> {
    None
}

/// Env marker set on every helper the companion supervisor spawns, so stop can
/// reap a child even before its own pid file is written.
pub(crate) const SUPERVISOR_ENV: &str = "COLA_COMPANION_SUPERVISOR";

/// Live cola/bridge processes carrying the companion supervisor marker (or,
/// on platforms that keep the creation parent, children of `supervisor_pid`).
pub(crate) fn marked_helper_pids(supervisor_pid: Option<i32>) -> Vec<i32> {
    let Ok(mut system) = System::new() else {
        return Vec::new();
    };
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .without_tasks()
            .with_environ(UpdateKind::Always),
    );
    let own = std::process::id() as i32;
    let marker = format!("{SUPERVISOR_ENV}=");
    let mut pids: Vec<i32> = system
        .processes()
        .values()
        .filter_map(|process| {
            let pid = process.pid().as_u32() as i32;
            if pid == own {
                return None;
            }
            let marked = process
                .environ()
                .iter()
                .any(|entry| entry.to_string_lossy().starts_with(&marker));
            let child = supervisor_pid
                .is_some_and(|parent| process.parent().map(|pid| pid.as_u32() as i32) == Some(parent));
            if (marked || child) && (is_bridge_process(pid) || crate::is_cola_process(pid)) {
                Some(pid)
            } else {
                None
            }
        })
        .collect();
    pids.sort_unstable();
    pids
}

/// Whether `pid` carries any companion supervisor marker. Used for a cola that
/// holds this state home's singleton lock, where an adopted runnable from a
/// crashed predecessor is still ours to stop.
pub(crate) fn is_companion_spawned(pid: i32) -> bool {
    let prefix = format!("{SUPERVISOR_ENV}=");
    crate::process::environ(pid).is_some_and(|env| env.iter().any(|entry| entry.starts_with(&prefix)))
}

/// Whether `pid` was spawned by this specific companion supervisor. Cleanup
/// must not touch another HOME's supervisor children for the same UID.
pub(crate) fn is_supervisor_child(pid: i32, supervisor_pid: i32) -> bool {
    let marker = format!("{SUPERVISOR_ENV}={supervisor_pid}");
    crate::process::environ(pid).is_some_and(|env| env.iter().any(|entry| entry == &marker))
}

/// Whether `pid` runs a cola/cola-companion binary (by executable name,
/// argv[0] name, or matching this binary), so a reused PID with just
/// `companion bridge` arguments is never accepted as our bridge.
pub(crate) fn is_cola_binary(pid: i32) -> bool {
    let own = std::env::current_exe()
        .ok()
        .and_then(|path| std::fs::canonicalize(path).ok());
    let matches = |path: &Path| {
        if own.as_ref().is_some_and(|own| {
            std::fs::canonicalize(path)
                .ok()
                .as_ref()
                .is_some_and(|candidate| candidate == own)
        }) {
            return true;
        }
        let base = path
            .file_name()
            .map(|name| name.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        base == "cola"
            || base == "cola.exe"
            || base == "cola-companion"
            || base == "cola-companion.exe"
            || base.starts_with("cola-")
    };
    let exe = crate::process::exe(pid);
    let argv0 = crate::process::cmd(pid).and_then(|cmd| cmd.into_iter().next());
    exe.as_deref().is_some_and(matches) || argv0.as_deref().is_some_and(|arg| matches(Path::new(arg)))
}

/// Whether `pid` is a running `cola companion bridge` process.
pub(crate) fn is_bridge_process(pid: i32) -> bool {
    if !is_cola_binary(pid) {
        return false;
    }
    let cmd = crate::process::cmd(pid).unwrap_or_default();
    cmd.iter().any(|arg| arg == "companion") && cmd.iter().any(|arg| arg == "bridge")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BridgeListener {
    Absent,
    Owned(i32),
    Foreign(String),
}

/// Who currently owns the bridge port. A listener is owned only when it is the
/// bridge named by this companion's pid file; any other listener is reported
/// as foreign instead of being adopted.
pub(crate) fn bridge_listener(port: u16, pid_file: &Path) -> BridgeListener {
    if !super::bridge::listening(port) {
        return BridgeListener::Absent;
    }
    let owned_pid = super::state::lock_owner(pid_file)
        .filter(|pid| crate::process::alive(*pid) && is_bridge_process(*pid));
    let pids = listening_pids(port);
    let listed = pids.as_ref().filter(|pids| !pids.is_empty()).map(|pids| {
        pids.iter()
            .map(|pid| format!("PID {pid}"))
            .collect::<Vec<_>>()
            .join("、")
    });
    match (owned_pid, pids) {
        (Some(pid), Some(pids)) if pids.contains(&pid) => BridgeListener::Owned(pid),
        (Some(_), Some(_)) => BridgeListener::Foreign(listed.unwrap_or_else(|| "PID 不匹配".to_string())),
        (Some(pid), None) => BridgeListener::Owned(pid),
        (None, Some(_)) => {
            BridgeListener::Foreign(listed.unwrap_or_else(|| "无法确认监听该端口的进程".to_string()))
        }
        (None, None) => BridgeListener::Foreign("无法确认监听该端口的进程".to_string()),
    }
}

/// Launch (or on macOS restart) ChatGPT Desktop with the transport env for
/// `mode`. Returns whether an existing Desktop instance was restarted.
pub(crate) fn launch_desktop(standalone: bool, port: u16) -> anyhow::Result<bool> {
    #[cfg(windows)]
    {
        if let Some(running) = process_views()
            .into_iter()
            .find(|process| is_chatgpt_process(process))
        {
            anyhow::bail!(
                "ChatGPT Desktop 已在运行 (PID {})；请完全退出（含托盘/助手进程）后再运行 `cola companion desktop`",
                running.pid
            );
        }
        let exe = desktop_executable()?;
        let mut command = Command::new(&exe);
        if let Some(parent) = exe.parent() {
            command.current_dir(parent);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if standalone {
            command.env_remove("CODEX_APP_SERVER_WS_URL");
        } else {
            command.env("CODEX_APP_SERVER_WS_URL", super::bridge::shared_url(port));
        }
        command
            .spawn()
            .map_err(|error| anyhow::anyhow!("cannot launch ChatGPT Desktop ({}): {error}", exe.display()))?;
        Ok(false)
    }
    #[cfg(target_os = "macos")]
    {
        macos_desktop::launch_or_relaunch(standalone, port)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (standalone, port);
        anyhow::bail!("{}", desktop_launch_unsupported_message(host_platform()))
    }
}

/// Restart a running ChatGPT Desktop so it picks up the saved mode, if macOS
/// is the host and Desktop is actually running. A no-op elsewhere.
pub(crate) fn relaunch_running_desktop_for_mode(mode: Mode) -> anyhow::Result<bool> {
    #[cfg(target_os = "macos")]
    {
        macos_desktop::relaunch_if_running(mode)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = mode;
        Ok(false)
    }
}

#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod macos_desktop {
    use super::*;
    use crate::companion::state::Mode;

    const QUIT_TIMEOUT: Duration = Duration::from_secs(8);
    const QUIT_WAIT: Duration = Duration::from_secs(10);

    fn app_bundle() -> anyhow::Result<PathBuf> {
        let detected = crate::codex::installation::detect_desktop();
        if let Some(location) = detected.install_location.filter(|path| path.is_dir()) {
            return Ok(location);
        }
        anyhow::bail!(
            "ChatGPT.app 未找到（检查 /Applications 或 ~/Applications）；`cola companion desktop` 只适用于安装了 ChatGPT Desktop 的 macOS 机器"
        )
    }

    fn running() -> Vec<ProcessView> {
        process_views().into_iter().filter(is_chatgpt_process).collect()
    }

    fn ensure_transport_env(mode: Mode, port: u16) -> anyhow::Result<()> {
        let action = env_action_for(HostPlatform::Macos, mode, port);
        apply_env(&action)?;
        let observation = read_managed_env(&action);
        let env = super::super::topology::env_status(mode, &action, observation);
        if env.state == "applied" {
            Ok(())
        } else {
            anyhow::bail!(
                "{}；无法通过 launchctl 应用 macOS Desktop 传输环境变量，未启动 ChatGPT Desktop",
                env.detail
            )
        }
    }

    fn quit_chatgpt() -> anyhow::Result<()> {
        if running().is_empty() {
            return Ok(());
        }
        let _ = crate::process::output_with_deadline(
            "osascript",
            &["-e", r#"tell application "ChatGPT" to quit"#],
            QUIT_TIMEOUT,
        );
        let deadline = std::time::Instant::now() + QUIT_WAIT;
        while !running().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        let remaining = running();
        if !remaining.is_empty() {
            for process in &remaining {
                let _ = crate::process::terminate(process.pid);
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !running().is_empty() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        let remaining = running();
        if !remaining.is_empty() {
            let pids = remaining
                .iter()
                .map(|process| process.pid.to_string())
                .collect::<Vec<_>>()
                .join("、");
            anyhow::bail!(
                "ChatGPT Desktop 未完全退出（PID {pids}）；请手动退出（含菜单栏/helper）后重试 `cola companion desktop`"
            );
        }
        Ok(())
    }

    fn open_bundle(app: &Path) -> anyhow::Result<()> {
        let path = app.to_string_lossy().into_owned();
        let status = Command::new("open")
            .args(["-n", "-a", &path])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|error| anyhow::anyhow!("cannot run `open -n -a {path}`: {error}"))?;
        anyhow::ensure!(status.success(), "`open -n -a {path}` failed with {status}");
        Ok(())
    }

    pub(super) fn launch_or_relaunch(standalone: bool, port: u16) -> anyhow::Result<bool> {
        let app = app_bundle()?;
        let mode = if standalone {
            Mode::Standalone
        } else {
            Mode::Shared
        };
        ensure_transport_env(mode, port)?;
        let restarted = !running().is_empty();
        if restarted {
            quit_chatgpt()?;
        }
        open_bundle(&app)?;
        Ok(restarted)
    }

    pub(super) fn relaunch_if_running(mode: Mode) -> anyhow::Result<bool> {
        if running().is_empty() {
            return Ok(false);
        }
        let app = app_bundle()?;
        ensure_transport_env(mode, super::super::bridge::DEFAULT_PORT)?;
        quit_chatgpt()?;
        open_bundle(&app)?;
        Ok(true)
    }
}

#[cfg(windows)]
fn desktop_executable() -> anyhow::Result<PathBuf> {
    crate::codex::installation::desktop_executable()
}

/// Spawn a background helper hidden from the console on Windows / its own
/// process group on Unix (except macOS launchd children, which stay in the
/// job's group so a job restart tears them down). Used for the supervisor,
/// bridge, and cola itself.
pub(crate) fn spawn_hidden(
    program: &Path,
    args: &[String],
    envs: &[(&str, String)],
    cwd: Option<&Path>,
) -> std::io::Result<u32> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (key, value) in envs {
        command.env(key, value);
    }
    command.env(SUPERVISOR_ENV, std::process::id().to_string());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Under launchd the helper must stay in the job's process group so a
        // `kickstart -k` restart tears down cola with the supervisor instead
        // of leaving an orphan for the next supervisor to adopt. A manually
        // started supervisor still detaches helpers into their own group.
        #[cfg(target_os = "macos")]
        let under_launchd = std::env::var("XPC_SERVICE_NAME").is_ok_and(|value| value == "com.cola.bot");
        #[cfg(not(target_os = "macos"))]
        let under_launchd = false;
        if !under_launchd {
            command.process_group(0);
        }
    }
    let mut child = command.spawn()?;
    let pid = child.id();
    // Reap on exit so repeated bridge/cola restarts do not leave zombies on Unix.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(pid)
}

/// Kill a companion-owned helper PID (bridge or supervisor). Identity is
/// checked by the caller's command-line predicate before this is called.
pub(crate) fn terminate(pid: i32) -> anyhow::Result<()> {
    crate::process::terminate(pid)
}

/// Wait until `pid` is gone or `timeout` expires.
pub(crate) fn wait_dead(pid: i32, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if !crate::process::alive(pid) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(pid: i32, parent: Option<i32>, name: &str, exe: &str, cmd: &[&str]) -> ProcessView {
        process_started(pid, parent, 0, name, exe, cmd)
    }

    fn process_started(
        pid: i32,
        parent: Option<i32>,
        start_time: u64,
        name: &str,
        exe: &str,
        cmd: &[&str],
    ) -> ProcessView {
        ProcessView {
            pid,
            parent,
            start_time,
            name: name.to_string(),
            exe: Some(PathBuf::from(exe)),
            cmd: cmd.iter().map(|argument| argument.to_string()).collect(),
        }
    }

    #[test]
    fn transport_env_differs_by_platform_and_mode() {
        assert_eq!(
            env_action_for(HostPlatform::Windows, Mode::Shared, 4500),
            EnvAction::Set {
                name: "CODEX_APP_SERVER_WS_URL",
                value: "ws://127.0.0.1:4500".to_string()
            }
        );
        assert_eq!(
            env_action_for(HostPlatform::Windows, Mode::Standalone, 4500),
            EnvAction::Unset {
                name: "CODEX_APP_SERVER_WS_URL"
            }
        );
        assert_eq!(
            env_action_for(HostPlatform::Macos, Mode::Shared, 4500),
            EnvAction::Set {
                name: "CODEX_APP_SERVER_USE_LOCAL_DAEMON",
                value: "1".to_string()
            }
        );
        assert_eq!(
            env_action_for(HostPlatform::Linux, Mode::Shared, 4500),
            EnvAction::Unsupported
        );
        assert_eq!(
            env_action_for(HostPlatform::Other, Mode::Shared, 4500),
            EnvAction::Unsupported
        );
    }

    #[test]
    fn linux_is_a_non_desktop_platform_with_a_direct_attach_message() {
        assert!(!HostPlatform::Linux.supports_desktop());
        assert!(!HostPlatform::Other.supports_desktop());
        assert!(HostPlatform::Windows.supports_desktop());
        assert!(HostPlatform::Macos.supports_desktop());
        let message = desktop_launch_unsupported_message(HostPlatform::Linux);
        assert!(message.contains("Linux"), "{message}");
        assert!(message.contains("--remote"), "{message}");
        assert!(!message.contains("macOS"), "{message}");
    }

    #[test]
    fn shared_env_is_cleared_until_services_are_ready() {
        assert_eq!(
            effective_env_action_for(HostPlatform::Windows, Mode::Shared, 4500, false),
            EnvAction::Unset {
                name: "CODEX_APP_SERVER_WS_URL"
            }
        );
        assert!(matches!(
            effective_env_action_for(HostPlatform::Windows, Mode::Shared, 4500, true),
            EnvAction::Set { .. }
        ));
        assert_eq!(
            effective_env_action_for(HostPlatform::Macos, Mode::Shared, 4500, false),
            EnvAction::Unset {
                name: "CODEX_APP_SERVER_USE_LOCAL_DAEMON"
            }
        );
    }

    #[test]
    fn netstat_peer_pid_matches_the_client_side_connection() {
        let output = "\
  TCP    127.0.0.1:4500     127.0.0.1:51234   ESTABLISHED    99
  TCP    127.0.0.1:51234    127.0.0.1:4500    ESTABLISHED    412
";
        assert_eq!(parse_netstat_peer_pid(output, 4500, 51234), Some(412));
        assert_eq!(parse_netstat_peer_pid(output, 4500, 51235), None);
    }

    #[test]
    fn reg_sz_value_is_trimmed_and_read_back() {
        let output = "\r\nHKEY_CURRENT_USER\\Environment\r\n    CODEX_APP_SERVER_WS_URL    REG_SZ    ws://127.0.0.1:4500\r\n";
        assert_eq!(parse_reg_sz(output).as_deref(), Some("ws://127.0.0.1:4500"));
        let expand = "\r\n    CODEX_APP_SERVER_WS_URL    REG_EXPAND_SZ    ws://127.0.0.1:4500\r\n";
        assert_eq!(parse_reg_sz(expand).as_deref(), Some("ws://127.0.0.1:4500"));
    }

    #[test]
    fn desktop_topology_finds_an_embedded_child_and_bridge_connection() {
        let processes = vec![
            process(10, None, "ChatGPT.exe", r"C:\Apps\ChatGPT.exe", &["ChatGPT.exe"]),
            process(
                11,
                Some(10),
                "codex.exe",
                r"C:\Apps\codex.exe",
                &["codex.exe", "app-server"],
            ),
            process(
                12,
                None,
                "explorer.exe",
                r"C:\Windows\explorer.exe",
                &["explorer.exe"],
            ),
        ];
        let topology = desktop_topology_from(&processes, Some(vec![10, 12]));
        assert_eq!(topology.processes.len(), 1);
        assert_eq!(topology.embedded.len(), 1);
        assert_eq!(topology.embedded[0].pid, 11);
        assert_eq!(topology.attached, Some(true));

        let without_connection = desktop_topology_from(&processes, Some(vec![12]));
        assert_eq!(without_connection.attached, Some(false));
    }

    #[test]
    fn an_embedded_codex_below_a_chatgpt_helper_is_still_detected() {
        let processes = vec![
            process(10, None, "ChatGPT.exe", r"C:\Apps\ChatGPT.exe", &["ChatGPT.exe"]),
            process(
                11,
                Some(10),
                "ChatGPT Helper.exe",
                r"C:\Apps\Helper.exe",
                &["Helper"],
            ),
            process(
                12,
                Some(11),
                "codex.exe",
                r"C:\Apps\codex.exe",
                &["codex.exe", "app-server"],
            ),
            process(
                20,
                None,
                "codex.exe",
                r"C:\Tools\codex.exe",
                &["codex.exe", "app-server"],
            ),
        ];
        let topology = desktop_topology_from(&processes, None);
        assert_eq!(
            topology
                .embedded
                .iter()
                .map(|child| child.pid)
                .collect::<Vec<_>>(),
            vec![12]
        );
        assert_eq!(topology.attached, None);
    }

    #[test]
    fn a_cola_codex_proxy_child_is_not_an_embedded_server() {
        let processes = vec![
            process(10, None, "ChatGPT.exe", r"C:\Apps\ChatGPT.exe", &["ChatGPT.exe"]),
            process(
                11,
                Some(10),
                "codex.exe",
                r"C:\Apps\codex.exe",
                &[
                    "codex.exe",
                    "app-server",
                    "proxy",
                    "--sock",
                    r"C:\Users\u\.codex\app-server-control\app-server-control.sock",
                ],
            ),
        ];
        let topology = desktop_topology_from(&processes, None);
        assert!(
            topology.embedded.is_empty(),
            "cola's app-server proxy is not Desktop's embedded server: {:?}",
            topology.embedded
        );
    }

    #[test]
    fn a_managed_daemon_is_not_an_embedded_server() {
        let processes = vec![
            process(10, None, "ChatGPT.exe", r"C:\Apps\ChatGPT.exe", &["ChatGPT.exe"]),
            process(
                11,
                Some(10),
                "codex.exe",
                r"C:\Apps\codex.exe",
                &[
                    "codex.exe",
                    "app-server",
                    "--listen",
                    "unix://",
                    "--analytics-default-enabled",
                    "--managed-daemon",
                ],
            ),
            process(
                12,
                Some(10),
                "codex.exe",
                r"C:\Apps\codex.exe",
                &["codex.exe", "app-server", "daemon", "pid-update-loop"],
            ),
        ];
        let topology = desktop_topology_from(&processes, None);
        assert!(
            topology.embedded.is_empty(),
            "managed daemon processes are not Desktop's embedded server: {:?}",
            topology.embedded
        );
    }

    #[test]
    fn a_reused_desktop_pid_is_not_an_ancestor_of_the_embedded_server() {
        let processes = vec![
            process_started(
                10,
                None,
                200,
                "ChatGPT.exe",
                r"C:\Apps\ChatGPT.exe",
                &["ChatGPT.exe"],
            ),
            process_started(
                11,
                Some(10),
                100,
                "codex.exe",
                r"C:\Apps\codex.exe",
                &["codex.exe", "app-server"],
            ),
        ];
        let topology = desktop_topology_from(&processes, None);
        assert!(
            topology.embedded.is_empty(),
            "a desktop process started after the codex child cannot be its parent: {:?}",
            topology.embedded
        );
    }

    #[test]
    fn netstat_established_pids_match_only_the_bridge_port() {
        let output = "\
  TCP    127.0.0.1:51234    127.0.0.1:4500    ESTABLISHED    412
  TCP    127.0.0.1:4500     127.0.0.1:51234   ESTABLISHED    99
  TCP    127.0.0.1:50000    127.0.0.1:4501    ESTABLISHED    77
  TCP    127.0.0.1:4500     0.0.0.0:0         LISTENING      55
  TCPv6  [::]:4500          [::]:0            LISTENING      56
";
        assert_eq!(parse_netstat_established(output, 4500), vec![99, 412]);
    }

    #[cfg(unix)]
    #[test]
    fn supervisor_marker_is_scoped_to_the_spawning_supervisor() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "read _line"])
            .env(SUPERVISOR_ENV, std::process::id().to_string())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn marked helper");
        let pid = child.id() as i32;
        let marker = format!("{SUPERVISOR_ENV}={}", std::process::id());
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline
            && !crate::process::environ(pid).is_some_and(|env| env.iter().any(|entry| entry == &marker))
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(is_companion_spawned(pid));
        assert!(!is_companion_spawned(std::process::id() as i32 + 1));
        assert!(is_supervisor_child(pid, std::process::id() as i32));
        assert!(!is_supervisor_child(pid, std::process::id() as i32 + 1));
        let _ = child.kill();
        let _ = child.wait();
    }

    #[cfg(unix)]
    #[test]
    fn an_unrelated_companion_bridge_command_line_is_not_our_bridge() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "read _line", "companion", "bridge"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn unrelated process");
        let pid = child.id() as i32;
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline && crate::process::cmd(pid).is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !is_bridge_process(pid),
            "an unrelated executable with companion/bridge args is not our bridge"
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn netstat_listening_pids_match_the_port_only() {
        let output = "\
  TCP    127.0.0.1:4500    0.0.0.0:0    LISTENING    55
  TCP    127.0.0.1:4500    127.0.0.1:51234 ESTABLISHED 99
  TCP    127.0.0.1:4501    0.0.0.0:0    LISTENING    66
";
        assert_eq!(parse_netstat_listening(output, 4500), vec![55]);
    }

    #[test]
    fn only_windows_uses_the_loopback_desktop_bridge() {
        assert!(HostPlatform::Windows.uses_bridge());
        assert!(!HostPlatform::Macos.uses_bridge());
        assert!(!HostPlatform::Linux.uses_bridge());
        assert!(!HostPlatform::Other.uses_bridge());
    }

    #[cfg(unix)]
    #[test]
    fn lsof_probe_separates_clean_no_match_from_stderr_diagnostics() {
        // Real commands exercise the captured status/stdout/stderr path without
        // relying on a shell (whose startup can fail when a parallel test leaves
        // the process cwd deleted): `cat` on a missing file exits 1 with stderr,
        // `false` exits 1 silently, and `echo` succeeds with stdout.
        assert_eq!(lsof_output_with(&["cat"], &["-U"]), None);
        assert_eq!(lsof_output_with(&["false"], &["-U"]), Some(String::new()));
        assert_eq!(lsof_output_with(&["echo"], &["-U"]), Some("-U\n".to_string()));
        assert_eq!(interpret_lsof_output(Some(1), b"", b"\n"), Some(String::new()));
        assert_eq!(interpret_lsof_output(Some(1), b"", b"boom"), None);
        assert_eq!(interpret_lsof_output(Some(2), b"", b""), None);
    }

    #[test]
    fn lsof_pairs_a_desktop_client_with_the_daemon_control_socket() {
        let socket = "/Users/u/.codex/app-server-control/app-server-control.sock";
        let daemon = format!(
            "COMMAND PID USER FD TYPE DEVICE SIZE/OFF NODE NAME\n\
             codex 50 u 5u unix 0x1a2b 0t0 {socket}\n\
             codex 50 u 6u unix 0x3c4d 0t0 {socket}\n\
             codex 50 u 7u unix 0x9fff 0t0 /tmp/other.sock\n"
        );
        let attached = "COMMAND PID USER FD TYPE DEVICE SIZE/OFF NODE NAME\n\
                        ChatGPT 10 u 20u unix 0x55 0t0 ->0x3c4d\n";
        let other = "COMMAND PID USER FD TYPE DEVICE SIZE/OFF NODE NAME\n\
                     ChatGPT 11 u 21u unix 0x66 0t0 ->0x9fff\n";
        let spellings = vec![socket.to_string()];
        let connected =
            lsof_connection_pids(&daemon, &[(10, attached.into()), (11, other.into())], &spellings);
        assert_eq!(connected, vec![10]);
    }

    #[test]
    fn netstat_exposure_flags_a_non_loopback_listener_only() {
        let loopback = "  TCP    127.0.0.1:4500    0.0.0.0:0    LISTENING    9\n";
        let alias = "  TCP    127.0.0.2:4500    0.0.0.0:0    LISTENING    9\n";
        let wildcard = "  TCP    0.0.0.0:4500      0.0.0.0:0    LISTENING    9\n";
        let v6_wild = "  TCPv6  [::]:4500       [::]:0       LISTENING    9\n";
        assert!(!parse_netstat_exposed(loopback, 4500));
        assert!(!parse_netstat_exposed(alias, 4500));
        assert!(parse_netstat_exposed(wildcard, 4500));
        assert!(parse_netstat_exposed(v6_wild, 4500));
        assert!(!parse_netstat_exposed(wildcard, 4501));
    }
}
