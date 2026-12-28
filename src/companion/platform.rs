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

    /// Whether Desktop attaches through the loopback WebSocket bridge. Both
    /// Windows and macOS Chat Desktop builds use the bridge; macOS's direct
    /// local-daemon branch is unreachable when local sessions carry config
    /// overrides (#1580).
    pub(crate) fn uses_bridge(self) -> bool {
        matches!(self, Self::Windows | Self::Macos)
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

/// The Desktop transport variable for a platform and mode. Windows and macOS
/// both point Desktop at the loopback bridge; other platforms are not managed.
pub(crate) fn env_action_for(platform: HostPlatform, mode: Mode, port: u16) -> EnvAction {
    match (platform, mode) {
        (HostPlatform::Windows | HostPlatform::Macos, Mode::Shared) => EnvAction::Set {
            name: "CODEX_APP_SERVER_WS_URL",
            value: super::bridge::shared_url(port),
        },
        (HostPlatform::Windows | HostPlatform::Macos, Mode::Standalone) => EnvAction::Unset {
            name: "CODEX_APP_SERVER_WS_URL",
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
                let result = macos_set_env(name, value);
                if result.is_ok() {
                    macos_clear_legacy_local_daemon_env(name);
                }
                result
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
                let result = macos_unset_env(name);
                if result.is_ok() {
                    macos_clear_legacy_local_daemon_env(name);
                }
                result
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
const ENV_NAME_VAR: &str = "COLA_COMPANION_ENV_NAME";
#[cfg(windows)]
const ENV_VALUE_VAR: &str = "COLA_COMPANION_ENV_VALUE";

#[cfg(any(windows, test))]
fn windows_set_env_script() -> &'static str {
    "[Environment]::SetEnvironmentVariable($env:COLA_COMPANION_ENV_NAME, $env:COLA_COMPANION_ENV_VALUE, 'User')"
}

#[cfg(any(windows, test))]
fn windows_unset_env_script() -> &'static str {
    "[Environment]::SetEnvironmentVariable($env:COLA_COMPANION_ENV_NAME, $null, 'User')"
}

#[cfg(windows)]
fn windows_set_env(name: &str, value: &str) -> anyhow::Result<()> {
    run_powershell(
        &[
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            windows_set_env_script(),
        ],
        &[(ENV_NAME_VAR, name), (ENV_VALUE_VAR, value)],
    )
}

#[cfg(windows)]
fn windows_unset_env(name: &str) -> anyhow::Result<()> {
    run_powershell(
        &[
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            windows_unset_env_script(),
        ],
        &[(ENV_NAME_VAR, name)],
    )
}

#[cfg(windows)]
fn run_powershell(args: &[&str], envs: &[(&str, &str)]) -> anyhow::Result<()> {
    for program in ["powershell.exe", "pwsh.exe"] {
        if let Some(output) = crate::process::output_with_deadline_env(program, args, envs, ENV_WRITE_TIMEOUT)
        {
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

/// Older cola releases configured the Desktop's direct local-daemon branch.
/// That branch is unreachable with local config overrides; remove the stale
/// variable whenever the loopback transport setting changes on macOS.
#[cfg(target_os = "macos")]
fn macos_clear_legacy_local_daemon_env(managed: &str) {
    const LEGACY: &str = "CODEX_APP_SERVER_USE_LOCAL_DAEMON";
    if managed == LEGACY {
        return;
    }
    if let Err(error) = macos_unset_env(LEGACY) {
        tracing::warn!("could not clear legacy {LEGACY}: {error}");
    }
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
    #[cfg(any(windows, target_os = "macos"))]
    {
        let _ = (processes, daemon_socket);
        bridge_connection_pids(port)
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

#[cfg(any(windows, target_os = "macos", test))]
fn endpoint_port(address: &str) -> Option<u16> {
    address.rsplit_once(':')?.1.parse().ok()
}

#[cfg(any(windows, target_os = "macos", test))]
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

#[cfg(any(windows, target_os = "macos", test))]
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

#[cfg(target_os = "macos")]
fn connection_peer_pid(listen_port: u16, peer_port: u16) -> Option<i32> {
    let filter = format!("-iTCP:{listen_port}");
    let output = lsof_output(&["-nP", "-F", "pcn", &filter, "-sTCP:ESTABLISHED"])?;
    parse_lsof_connection_peer_pid(&output, listen_port, peer_port)
}

/// Whether the loopback client on `peer_port` belongs to the current user.
/// Windows and macOS expose the owning PID through netstat/lsof; the retry
/// covers the tiny window between `accept` and the connection table reporting
/// the established row. Other platforms accept (no shared-host user boundary
/// target in this phase).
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
    #[cfg(target_os = "macos")]
    {
        for _ in 0..10 {
            if let Some(pid) = connection_peer_pid(listen_port, peer_port) {
                return crate::process::same_user(pid);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (listen_port, peer_port);
        true
    }
}

/// Pick the client-side PID for one established loopback connection from
/// `lsof -nP -F pcn` output: its local port is the accepted peer port and its
/// remote port is the bridge listener port. The bridge's own accepted-socket
/// row has those ports reversed and must not be accepted as the client.
#[cfg(any(target_os = "macos", test))]
fn parse_lsof_connection_peer_pid(output: &str, listen_port: u16, peer_port: u16) -> Option<i32> {
    let mut current_pid = None;
    for line in output.lines() {
        let Some((tag, value)) = line.split_at_checked(1) else {
            continue;
        };
        match tag {
            "p" => current_pid = value.parse::<i32>().ok().filter(|pid| *pid > 0),
            "n" => {
                let Some(pid) = current_pid else {
                    continue;
                };
                let Some((local, remote)) = value.split_once("->") else {
                    continue;
                };
                if is_loopback_host(endpoint_host(local))
                    && is_loopback_host(endpoint_host(remote))
                    && endpoint_port(local) == Some(peer_port)
                    && endpoint_port(remote) == Some(listen_port)
                {
                    return Some(pid);
                }
            }
            _ => {}
        }
    }
    None
}

/// Parse macOS `lsof -nP -F pcn -iTCP:<port>` field output: processes holding
/// an established connection touching `port` on either endpoint. The bridge
/// listener PID also appears once a client connects; callers intersect this
/// with Desktop PIDs.
#[cfg(any(target_os = "macos", test))]
fn parse_lsof_tcp_established_pids(output: &str, port: u16) -> Vec<i32> {
    let mut current_pid = None;
    let mut pids = Vec::new();
    for line in output.lines() {
        let Some((tag, value)) = line.split_at_checked(1) else {
            continue;
        };
        match tag {
            "p" => current_pid = value.parse::<i32>().ok().filter(|pid| *pid > 0),
            "n" => {
                let Some(pid) = current_pid else {
                    continue;
                };
                let Some((local, remote)) = value.split_once("->") else {
                    continue;
                };
                if !is_loopback_host(endpoint_host(local)) || !is_loopback_host(endpoint_host(remote)) {
                    continue;
                }
                if endpoint_port(local) == Some(port) || endpoint_port(remote) == Some(port) {
                    pids.push(pid);
                }
            }
            _ => {}
        }
    }
    pids.sort_unstable();
    pids.dedup();
    pids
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

#[cfg(any(windows, target_os = "macos"))]
fn bridge_connection_pids(port: u16) -> Option<Vec<i32>> {
    #[cfg(windows)]
    {
        return Some(parse_netstat_established(&netstat_tcp()?, port));
    }
    #[cfg(target_os = "macos")]
    {
        let filter = format!("-iTCP:{port}");
        let output = lsof_output(&["-nP", "-F", "pcn", &filter, "-sTCP:ESTABLISHED"])?;
        return Some(parse_lsof_tcp_established_pids(&output, port));
    }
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
            .with_environ(UpdateKind::Always)
            .with_cmd(UpdateKind::Always),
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
                .any(|entry| entry.to_string_lossy().starts_with(&marker))
                || companion_marker_in_args(process.cmd()).is_some();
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

/// The hidden argument carrying the spawning supervisor's PID on platforms
/// where the child cannot inherit a custom environment block safely.
pub(crate) const COMPANION_MARKER_ARG: &str = "--companion-marker";

/// The companion marker PID from the environment or the hidden command-line
/// argument. The argument is the Windows carrier; the environment marker
/// remains the Unix carrier.
fn companion_marker_in_args(args: &[std::ffi::OsString]) -> Option<i32> {
    let index = args
        .iter()
        .position(|arg| arg.as_os_str() == std::ffi::OsStr::new(COMPANION_MARKER_ARG))?;
    args.get(index + 1)?.to_str()?.parse().ok()
}

fn companion_marker_from_args(args: &[String]) -> Option<i32> {
    let index = args.iter().position(|arg| arg == COMPANION_MARKER_ARG)?;
    args.get(index + 1)?.parse().ok()
}

fn companion_marker(pid: i32) -> Option<i32> {
    if let Some(cmd) = crate::process::cmd(pid)
        && let Some(marker) = companion_marker_from_args(&cmd)
    {
        return Some(marker);
    }
    let prefix = format!("{SUPERVISOR_ENV}=");
    let entry = crate::process::environ(pid)
        .and_then(|env| env.into_iter().find(|entry| entry.starts_with(&prefix)))?;
    entry.strip_prefix(&prefix).and_then(|value| value.parse().ok())
}

/// Whether `pid` carries any companion supervisor marker. Used for a cola that
/// holds this state home's singleton lock, where an adopted runnable from a
/// crashed predecessor is still ours to stop.
pub(crate) fn is_companion_spawned(pid: i32) -> bool {
    companion_marker(pid).is_some()
}

/// Whether `pid` was spawned by this specific companion supervisor. Cleanup
/// must not touch another HOME's supervisor children for the same UID.
pub(crate) fn is_supervisor_child(pid: i32, supervisor_pid: i32) -> bool {
    companion_marker(pid) == Some(supervisor_pid)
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

/// Refuse a second Desktop launch while ChatGPT Desktop is already running;
/// the user must fully quit it (including tray/helper processes) first.
#[cfg(any(windows, test))]
fn ensure_desktop_not_running(processes: &[ProcessView]) -> anyhow::Result<()> {
    if let Some(running) = processes.iter().find(|process| is_chatgpt_process(process)) {
        anyhow::bail!(
            "ChatGPT Desktop 已在运行 (PID {})；请完全退出（含托盘/助手进程）后再运行 `cola companion desktop`",
            running.pid
        );
    }
    Ok(())
}

/// Build the Windows Desktop launch command with the transport environment
/// applied directly to the child (independent of the persisted user env).
#[cfg(any(windows, test))]
fn windows_desktop_command(exe: &Path, standalone: bool, port: u16) -> Command {
    let mut command = Command::new(exe);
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
}

#[cfg(any(windows, test))]
fn launch_desktop_windows_with(
    processes: &[ProcessView],
    executable: anyhow::Result<PathBuf>,
    standalone: bool,
    port: u16,
    spawn: impl FnOnce(&mut Command) -> std::io::Result<()>,
) -> anyhow::Result<bool> {
    ensure_desktop_not_running(processes)?;
    let exe = executable?;
    let mut command = windows_desktop_command(&exe, standalone, port);
    spawn(&mut command)
        .map_err(|error| anyhow::anyhow!("cannot launch ChatGPT Desktop ({}): {error}", exe.display()))?;
    Ok(false)
}

/// Launch (or on macOS restart) ChatGPT Desktop with the transport env for
/// `mode`. Returns whether an existing Desktop instance was restarted.
pub(crate) fn launch_desktop(standalone: bool, port: u16) -> anyhow::Result<bool> {
    #[cfg(windows)]
    {
        launch_desktop_windows_with(
            &process_views(),
            desktop_executable(),
            standalone,
            port,
            |command| command.spawn().map(|_| ()),
        )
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
pub(crate) fn spawn_hidden(program: &Path, args: &[String], cwd: Option<&Path>) -> std::io::Result<u32> {
    #[cfg(windows)]
    {
        return crate::windows_process::spawn_detached_hidden(program, args, cwd);
    }
    #[cfg(not(windows))]
    {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command.env(SUPERVISOR_ENV, std::process::id().to_string());
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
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
    fn windows_env_scripts_read_name_and_value_from_environment() {
        let set = windows_set_env_script();
        assert!(set.contains("$env:COLA_COMPANION_ENV_NAME"), "{set}");
        assert!(set.contains("$env:COLA_COMPANION_ENV_VALUE"), "{set}");
        assert!(
            !set.contains("SetEnvironmentVariable('"),
            "values must not be interpolated: {set}"
        );
        let unset = windows_unset_env_script();
        assert!(unset.contains("$env:COLA_COMPANION_ENV_NAME"), "{unset}");
        assert!(unset.contains("$null"), "{unset}");
        assert!(!unset.contains("SetEnvironmentVariable('"), "{unset}");
    }

    #[cfg(windows)]
    fn wait_for_file(path: &Path) -> String {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !path.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::fs::read_to_string(path).expect("hidden child wrote its marker")
    }

    #[cfg(windows)]
    #[test]
    fn spawn_hidden_starts_a_detached_hidden_child_with_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = std::env::var_os("COMSPEC")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows\System32\cmd.exe"));
        let pid = spawn_hidden(
            &cmd,
            &["/C".to_string(), "echo %CD%>marker.txt".to_string()],
            Some(dir.path()),
        )
        .expect("spawn hidden cmd.exe");
        assert!(pid > 0);
        let cwd = wait_for_file(&dir.path().join("marker.txt"));
        assert_eq!(
            std::fs::canonicalize(cwd.trim()).unwrap(),
            std::fs::canonicalize(dir.path()).unwrap()
        );
    }

    #[cfg(windows)]
    #[test]
    fn spawn_hidden_child_does_not_inherit_a_console() {
        use std::io::IsTerminal;

        if std::path::Path::new("probe-mode").exists() {
            let state = format!(
                "{},{},{}",
                std::io::stdin().is_terminal(),
                std::io::stdout().is_terminal(),
                std::io::stderr().is_terminal()
            );
            std::fs::write("tty-probe.txt", state).unwrap();
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("probe-mode"), b"1").unwrap();
        let exe = std::env::current_exe().expect("test executable");
        let args = vec![
            "--exact".to_string(),
            "companion::platform::tests::spawn_hidden_child_does_not_inherit_a_console".to_string(),
        ];
        spawn_hidden(&exe, &args, Some(dir.path())).expect("spawn hidden probe");
        assert_eq!(
            wait_for_file(&dir.path().join("tty-probe.txt")).trim(),
            "false,false,false",
            "a hidden helper must not receive console/tty standard streams"
        );
    }

    #[test]
    fn appx_query_reads_version_and_install_location() {
        let query = crate::codex::installation::parse_appx_query(
            "VERSION=26.1215.22330.0\nLOCATION=/Apps/OpenAI.Codex\n",
        );
        assert_eq!(query.package_version.as_deref(), Some("26.1215.22330.0"));
        assert_eq!(
            query.install_location.as_deref(),
            Some(Path::new("/Apps/OpenAI.Codex"))
        );
        assert!(query.error.is_none());
        let empty = crate::codex::installation::parse_appx_query("");
        assert!(empty.package_version.is_none());
        assert!(empty.install_location.is_none());
    }

    #[test]
    fn desktop_executable_resolves_chatgpt_under_the_appx_location() {
        let location = PathBuf::from("/Apps/OpenAI.Codex");
        let expected = location.join("app").join("ChatGPT.exe");
        let exe = crate::codex::installation::desktop_executable_from(
            crate::codex::installation::DesktopPackageQuery {
                package_version: Some("26.1215.22330.0".to_string()),
                install_location: Some(location),
                error: None,
            },
            |path| path == expected,
        )
        .expect("packaged ChatGPT.exe");
        assert_eq!(exe, expected);
    }

    #[test]
    fn desktop_executable_surfaces_the_appx_query_error() {
        let error = crate::codex::installation::desktop_executable_from(
            crate::codex::installation::DesktopPackageQuery {
                error: Some("Get-AppxPackage failed".to_string()),
                ..crate::codex::installation::DesktopPackageQuery::default()
            },
            |_| true,
        )
        .unwrap_err();
        assert!(error.to_string().contains("Get-AppxPackage failed"), "{error}");
    }

    #[test]
    fn desktop_executable_reports_an_uninstalled_package() {
        let missing = crate::codex::installation::desktop_executable_from(
            crate::codex::installation::DesktopPackageQuery::default(),
            |_| true,
        )
        .unwrap_err();
        assert!(missing.to_string().contains("not installed"), "{missing}");
    }

    #[test]
    fn desktop_executable_reports_a_missing_chatgpt_exe() {
        let no_exe = crate::codex::installation::desktop_executable_from(
            crate::codex::installation::DesktopPackageQuery {
                install_location: Some(PathBuf::from("/Apps/OpenAI.Codex")),
                ..crate::codex::installation::DesktopPackageQuery::default()
            },
            |_| false,
        )
        .unwrap_err();
        assert!(no_exe.to_string().contains("executable is missing"), "{no_exe}");
    }

    #[test]
    fn marker_argument_parses_the_supervisor_pid() {
        let args = vec![
            "cola".to_string(),
            COMPANION_MARKER_ARG.to_string(),
            "77".to_string(),
            "--config".to_string(),
        ];
        assert_eq!(companion_marker_from_args(&args), Some(77));
        assert_eq!(companion_marker_from_args(&["cola".to_string()]), None);
        assert_eq!(
            companion_marker_from_args(&[COMPANION_MARKER_ARG.to_string(), "bad".to_string()]),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn command_line_marker_identifies_the_spawning_supervisor() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "read _line", COMPANION_MARKER_ARG, "77"])
            .env_remove(SUPERVISOR_ENV)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn marked helper");
        let pid = child.id() as i32;
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline && crate::process::cmd(pid).is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(is_companion_spawned(pid));
        assert!(is_supervisor_child(pid, 77));
        assert!(!is_supervisor_child(pid, 78));
        let _ = child.kill();
        let _ = child.wait();
    }

    #[cfg(unix)]
    #[test]
    fn marked_helper_pids_finds_a_console_marker_without_environment_marker() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("cola");
        std::fs::copy("/bin/sh", &link).unwrap();
        let mut child = std::process::Command::new(&link)
            .args([
                "-c",
                "read _line",
                "companion",
                "bridge",
                COMPANION_MARKER_ARG,
                "77",
            ])
            .env_remove(SUPERVISOR_ENV)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn marked bridge");
        let pid = child.id() as i32;
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline && !is_bridge_process(pid) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(is_bridge_process(pid));
        assert!(
            marked_helper_pids(None).contains(&pid),
            "the console marker alone must be enough when no supervisor PID is known"
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn windows_launch_desktop_flow_resolves_and_spawns_chatgpt_with_transport_env() {
        let location = PathBuf::from("/Apps/OpenAI.Codex");
        let expected = location.join("app").join("ChatGPT.exe");
        let executable = crate::codex::installation::desktop_executable_from(
            crate::codex::installation::DesktopPackageQuery {
                package_version: Some("26.1215.22330.0".to_string()),
                install_location: Some(location),
                error: None,
            },
            |path| path == expected,
        );
        let spawned = std::cell::Cell::new(false);
        let result = launch_desktop_windows_with(&[], executable, false, 4500, |command| {
            assert_eq!(command.get_program(), expected.as_os_str());
            let envs: Vec<_> = command.get_envs().collect();
            assert!(envs.iter().any(|(name, value)| *name == "CODEX_APP_SERVER_WS_URL"
                && *value == Some(std::ffi::OsStr::new("ws://127.0.0.1:4500"))));
            spawned.set(true);
            Ok(())
        })
        .expect("launch Desktop");
        assert!(spawned.get());
        assert!(!result);
    }

    #[test]
    fn windows_launch_desktop_refuses_a_running_desktop_before_queries() {
        let processes = vec![process(
            10,
            None,
            "ChatGPT.exe",
            r"C:\Apps\ChatGPT.exe",
            &["ChatGPT.exe"],
        )];
        let error = launch_desktop_windows_with(
            &processes,
            Err(anyhow::anyhow!("executable lookup must not run")),
            false,
            4500,
            |_| panic!("spawn must not run"),
        )
        .expect_err("running Desktop must refuse");
        assert!(error.to_string().contains("PID 10"), "{error}");
    }

    #[test]
    fn windows_launch_desktop_reports_a_spawn_failure_with_the_executable() {
        let exe = PathBuf::from("/Apps/OpenAI.Codex/app/ChatGPT.exe");
        let error = launch_desktop_windows_with(&[], Ok(exe.clone()), true, 4500, |_| {
            Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing exe"))
        })
        .expect_err("spawn failure reported");
        assert!(error.to_string().contains(&exe.display().to_string()), "{error}");
        assert!(error.to_string().contains("missing exe"), "{error}");
    }

    #[test]
    fn windows_command_line_quotes_paths_and_arguments() {
        let line = crate::windows_process::command_line(
            Path::new(r"C:\My Apps\cola.exe"),
            &[
                "companion".to_string(),
                "run".to_string(),
                "a b".to_string(),
                "quote\"inside".to_string(),
                "trail \\".to_string(),
            ],
        );
        assert_eq!(
            line,
            r#""C:\My Apps\cola.exe" companion run "a b" "quote\"inside" "trail \\""#
        );
        assert_eq!(
            crate::windows_process::command_line(Path::new("cola.exe"), &[]),
            "cola.exe"
        );
    }

    #[test]
    fn windows_desktop_command_applies_the_transport_env() {
        let exe = Path::new(r"C:\Apps\ChatGPT\app\ChatGPT.exe");
        let shared = windows_desktop_command(exe, false, 4500);
        assert_eq!(shared.get_program(), exe.as_os_str());
        assert_eq!(shared.get_current_dir(), exe.parent());
        let envs: Vec<_> = shared.get_envs().collect();
        assert!(
            envs.iter().any(|(name, value)| *name == "CODEX_APP_SERVER_WS_URL"
                && *value == Some(std::ffi::OsStr::new("ws://127.0.0.1:4500"))),
            "{envs:?}"
        );
        let standalone = windows_desktop_command(exe, true, 4500);
        let envs: Vec<_> = standalone.get_envs().collect();
        assert!(
            envs.iter()
                .any(|(name, value)| *name == "CODEX_APP_SERVER_WS_URL" && value.is_none()),
            "standalone removes the shared URL: {envs:?}"
        );
    }

    #[test]
    fn launch_desktop_refuses_when_chatgpt_is_already_running() {
        let processes = vec![process(
            10,
            None,
            "ChatGPT.exe",
            r"C:\Apps\ChatGPT.exe",
            &["ChatGPT.exe"],
        )];
        let error = ensure_desktop_not_running(&processes).unwrap_err();
        assert!(error.to_string().contains("PID 10"), "{error}");
        ensure_desktop_not_running(&[]).expect("no running Desktop launches");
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
                name: "CODEX_APP_SERVER_WS_URL",
                value: "ws://127.0.0.1:4500".to_string()
            }
        );
        assert_eq!(
            env_action_for(HostPlatform::Macos, Mode::Standalone, 4500),
            EnvAction::Unset {
                name: "CODEX_APP_SERVER_WS_URL"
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
                name: "CODEX_APP_SERVER_WS_URL"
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
    fn desktop_platforms_use_the_loopback_desktop_bridge() {
        assert!(HostPlatform::Windows.uses_bridge());
        assert!(HostPlatform::Macos.uses_bridge());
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
    fn lsof_tcp_established_finds_clients_on_the_bridge_port() {
        let output = "\
p10
cChatGPT
n127.0.0.1:51234->127.0.0.1:4500
p11
cChatGPT
n127.0.0.1:51235->127.0.0.1:4501
p50
ccola
n127.0.0.1:4500->127.0.0.1:51234
p51
cChatGPT
n127.0.0.1:4500
p60
cChatGPT
n127.0.0.1:51236->8.8.8.8:4500
";
        assert_eq!(parse_lsof_tcp_established_pids(output, 4500), vec![10, 50]);
        assert_eq!(parse_lsof_tcp_established_pids(output, 4501), vec![11]);
        assert_eq!(
            parse_lsof_connection_peer_pid(output, 4500, 51234),
            Some(10),
            "the client-side row identifies the accepted peer, not the bridge row"
        );
        assert_eq!(parse_lsof_connection_peer_pid(output, 4500, 51235), None);
        assert_eq!(
            parse_lsof_connection_peer_pid(output, 4500, 51236),
            None,
            "a remote endpoint on the same port is not the loopback bridge"
        );
        let topology = desktop_topology_from(
            &[
                process(
                    10,
                    None,
                    "ChatGPT",
                    "/Applications/ChatGPT.app/Contents/MacOS/ChatGPT",
                    &["ChatGPT"],
                ),
                process(
                    11,
                    None,
                    "ChatGPT Helper",
                    "/Applications/ChatGPT.app/Contents/MacOS/ChatGPT Helper",
                    &["Helper"],
                ),
            ],
            Some(parse_lsof_tcp_established_pids(output, 4500)),
        );
        assert_eq!(topology.attached, Some(true));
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
    #[cfg(unix)]
    #[test]
    fn bridge_listener_distinguishes_absent_owned_and_foreign() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("companion-bridge.pid");

        let unbound = super::super::bridge::bind(0).unwrap();
        let unbound_port = unbound.local_addr().unwrap().port();
        drop(unbound);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while super::super::bridge::listening(unbound_port) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(bridge_listener(unbound_port, &pid_file), BridgeListener::Absent);

        let foreign = super::super::bridge::bind(0).unwrap();
        let foreign_port = foreign.local_addr().unwrap().port();
        assert!(
            matches!(
                bridge_listener(foreign_port, &pid_file),
                BridgeListener::Foreign(_)
            ),
            "a listener with no owned pid file is foreign"
        );
        drop(foreign);

        let link = dir.path().join("cola");
        std::fs::copy("/bin/sh", &link).unwrap();
        let owned = super::super::bridge::bind(0).unwrap();
        let owned_port = owned.local_addr().unwrap().port();
        let mut child = std::process::Command::new(&link)
            .args(["-c", "read _line", "companion", "bridge"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        std::fs::write(&pid_file, format!("{pid}\n")).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline && !is_bridge_process(pid) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(is_bridge_process(pid));
        assert!(
            matches!(bridge_listener(owned_port, &pid_file), BridgeListener::Owned(owner) if owner == pid)
        );
        let _ = child.kill();
        let _ = child.wait();
        drop(owned);
    }
}
