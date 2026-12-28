//! The companion supervisor: keeps the Codex daemon, loopback bridge, cola,
//! and the Desktop transport mode alive with bounded restart backoff.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::codex::installation::{self, InstallationProfile};
use crate::config::{self, ClientKind};
use crate::state::StateLayout;

use super::bridge;
use super::platform;
use super::state::{self, Mode, SupervisorLock};
use super::topology;

const BASE_BACKOFF: Duration = Duration::from_secs(5);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const READY_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

const KEY_ENV: &str = "环境变量";
const KEY_DAEMON: &str = "Codex app-server daemon";
const KEY_BRIDGE: &str = "Bridge";
const KEY_COLA: &str = "Cola";
const KEY_DESKTOP: &str = "Desktop";

#[derive(Default)]
struct RetryState {
    failures: u32,
    next_at: Option<Instant>,
}

#[derive(Default)]
struct Memo {
    last: HashMap<&'static str, String>,
    retry: HashMap<&'static str, RetryState>,
    ready: HashMap<&'static str, bool>,
}

impl Memo {
    fn may_attempt(&self, key: &'static str, force: bool) -> bool {
        if force {
            return true;
        }
        self.retry
            .get(key)
            .and_then(|state| state.next_at)
            .is_none_or(|next| Instant::now() >= next)
    }

    fn record(&mut self, key: &'static str, result: Result<String, String>) {
        let (line, ok) = match result {
            Ok(detail) => (detail, true),
            Err(error) => (format!("失败：{error}"), false),
        };
        if self.last.get(key).map(String::as_str) != Some(line.as_str()) {
            if ok {
                tracing::info!("companion {key}: {line}");
            } else {
                tracing::warn!("companion {key}: {line}");
            }
            self.last.insert(key, line);
        }
        let retry = self.retry.entry(key).or_default();
        if ok {
            retry.failures = 0;
            retry.next_at = None;
        } else {
            retry.failures = retry.failures.saturating_add(1);
            let delay = state::backoff_delay(retry.failures, BASE_BACKOFF, MAX_BACKOFF);
            retry.next_at = Some(Instant::now() + delay);
        }
        self.ready.insert(key, ok);
    }

    fn set_ready(&mut self, key: &'static str, ready: bool) {
        self.ready.insert(key, ready);
    }

    fn is_ready(&self, key: &'static str) -> bool {
        self.ready.get(key).copied().unwrap_or(false)
    }

    fn note_ok(&mut self, key: &'static str, detail: String) {
        if self.last.get(key).map(String::as_str) != Some(detail.as_str()) {
            tracing::info!("companion {key}: {detail}");
            self.last.insert(key, detail);
        }
    }
}

/// Run until a shutdown signal. Holds the companion singleton lock so a
/// duplicate launcher exits quietly. On SIGTERM/SIGINT the supervisor stops
/// its supervised cola/helpers and exits cleanly, leaving the shared Codex
/// daemon running (ADR-0090).
pub(crate) async fn run(config: Option<&str>, interval: Duration) -> anyhow::Result<()> {
    let layout = StateLayout::default();
    let Some(lock) = SupervisorLock::acquire(layout.companion_lock())? else {
        tracing::info!("companion supervisor is already running; exiting duplicate");
        return Ok(());
    };
    tracing::info!(
        "companion supervisor started (pid {}, {})",
        std::process::id(),
        crate::version::display_version()
    );
    let interval = interval.max(Duration::from_secs(1));
    let mut memo = Memo::default();
    let mut shutdown = ShutdownSignals::new()?;
    loop {
        if wait_or_shutdown(cycle(config, &mut memo, false), shutdown.recv()).await {
            break;
        }
        if wait_or_shutdown(tokio::time::sleep(interval), shutdown.recv()).await {
            break;
        }
    }
    tracing::info!(
        "companion supervisor stopping; stopping supervised cola/helpers and leaving the shared \
         Codex daemon running"
    );
    stop_supervisor_owned_helpers(&layout);
    drop(lock);
    Ok(())
}

/// Await `work` unless a shutdown signal wins first. The biased select makes a
/// signal that arrived during a synchronous wait take precedence over a work
/// future that is also ready. Dropping a cancelled cycle leaves the shared
/// daemon alone; supervisor-owned children are cleaned up by the caller.
async fn wait_or_shutdown<W, S>(work: W, shutdown: S) -> bool
where
    W: std::future::Future<Output = ()>,
    S: std::future::Future<Output = ()>,
{
    tokio::select! {
        biased;
        _ = shutdown => true,
        _ = work => false,
    }
}

struct ShutdownSignals {
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
}

impl ShutdownSignals {
    fn new() -> anyhow::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Ok(Self {
                terminate: signal(SignalKind::terminate())?,
                interrupt: signal(SignalKind::interrupt())?,
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self {})
        }
    }

    async fn recv(&mut self) {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.terminate.recv() => {}
                _ = self.interrupt.recv() => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

/// Stop the companion-owned cola/bridge/helpers (including a runnable recorded
/// by a crashed predecessor and adopted by this supervisor). Each stop is
/// best-effort so one unkillable process cannot leave the others running; the
/// shared Codex daemon is explicitly not touched.
fn stop_supervisor_owned_helpers(layout: &StateLayout) {
    let supervisor = std::process::id() as i32;
    if let crate::LockState::Held(pid) = crate::lock_state()
        && pid != supervisor
        && platform::is_companion_spawned(pid)
        && let Err(error) = stop_pid(pid, "companion 启动的 cola")
    {
        tracing::warn!("could not stop companion-spawned cola (PID {pid}): {error}");
    }
    match stop_spawned_cola(layout) {
        Ok(Some(pid)) => tracing::info!("stopped companion-spawned cola (PID {pid})"),
        Ok(None) => {}
        Err(error) => tracing::warn!("could not reap companion-cola pid file: {error}"),
    }
    match stop_bridge(layout) {
        Ok(Some(pid)) => tracing::info!("stopped companion bridge (PID {pid})"),
        Ok(None) => {}
        Err(error) => tracing::warn!("could not stop companion bridge: {error}"),
    }
    for pid in platform::marked_helper_pids(Some(supervisor)) {
        if pid != supervisor
            && platform::is_supervisor_child(pid, supervisor)
            && crate::process::alive(pid)
            && let Err(error) = stop_pid(pid, "companion helper")
        {
            tracing::warn!("could not stop companion helper (PID {pid}): {error}");
        }
    }
}

/// One forced pass for `cola companion repair`. Takes the supervisor lock so a
/// live supervisor cannot race the same bridge/cola/env mutations; when one is
/// already running, `repair` only reports that fact and leaves the pass to it.
pub(crate) async fn repair(config: Option<&str>) -> anyhow::Result<()> {
    let layout = StateLayout::default();
    if !repair_at(&layout, config).await? {
        println!("companion supervisor 正在运行；跳过 repair（由 supervisor 执行监督）");
    }
    Ok(())
}

async fn repair_at(layout: &StateLayout, config: Option<&str>) -> anyhow::Result<bool> {
    let Some(lock) = SupervisorLock::acquire(layout.companion_lock())? else {
        return Ok(false);
    };
    let mut memo = Memo::default();
    cycle_with_layout(config, layout, &mut memo, true).await;
    for key in [KEY_ENV, KEY_DAEMON, KEY_BRIDGE, KEY_COLA, KEY_DESKTOP] {
        if let Some(line) = memo.last.get(key) {
            println!("{key}: {line}");
        }
    }
    drop(lock);
    Ok(true)
}

enum CycleMode {
    Full(Mode),
    ColaOnly(String),
}

fn cycle_mode(loaded: anyhow::Result<Mode>) -> CycleMode {
    match loaded {
        Ok(mode) => CycleMode::Full(mode),
        Err(error) => CycleMode::ColaOnly(error.to_string()),
    }
}

/// When companion mode state is unreadable (for example a downgrade encounters
/// a newer `companion.json`), Desktop transport supervision is skipped but a
/// non-Desktop platform still starts the active Codex client's shared daemon
/// with cola.
fn cola_only_starts_daemon(host: platform::HostPlatform, codex: bool) -> bool {
    !host.supports_desktop() && codex
}

async fn cycle(config: Option<&str>, memo: &mut Memo, force: bool) {
    let layout = StateLayout::default();
    cycle_with_layout(config, &layout, memo, force).await;
}

async fn cycle_with_layout(config: Option<&str>, layout: &StateLayout, memo: &mut Memo, force: bool) {
    let config_path = config::resolve_path_from_env(config);
    let loaded = config_path.as_deref().map(config::load);
    let cfg = match &loaded {
        Some(Ok(cfg)) => Some(cfg),
        _ => None,
    };
    let active = cfg.and_then(|cfg| cfg.active_client().ok());
    let codex = active
        .as_ref()
        .is_some_and(|active| active.kind == ClientKind::Codex);
    let daemon_start_allowed = daemon_start_allowed(active.as_ref());
    let host = platform::host_platform();
    let mode = match cycle_mode(state::load_mode(layout)) {
        CycleMode::Full(mode) => mode,
        CycleMode::ColaOnly(error) => {
            memo.record(KEY_ENV, Err(format!("companion 状态文件不可用：{error}")));
            if cola_only_starts_daemon(host, codex) {
                supervise_daemon(daemon_start_allowed, memo, force).await;
            }
            if memo.may_attempt(KEY_COLA, force) {
                memo.record(KEY_COLA, ensure_cola(config_path.as_deref(), layout));
            }
            return;
        }
    };
    let port = bridge::DEFAULT_PORT;
    let environment = crate::codex::discovery::Environment::from_env().ok();
    let detected = installation::detect_desktop();
    let cli_installed = environment
        .as_ref()
        .map(installation::cli_installed)
        .unwrap_or_else(installation::path_cli_installed);
    let profile = if detected.query_error.is_some() {
        InstallationProfile::Unknown
    } else {
        InstallationProfile::from_installed(detected.installed, cli_installed)
    };
    let desktop_scope = desktop_scope(profile, detected.query_error.is_some());
    let bridge_scope = desktop_scope && host.uses_bridge();
    let daemon_socket = environment
        .as_ref()
        .map(crate::codex::discovery::Environment::socket);

    if codex {
        if desktop_scope {
            clear_unsafe_shared_env(mode, port, host.uses_bridge(), layout, memo, force);
        }
        supervise_daemon(daemon_start_allowed, memo, force).await;
        supervise_bridge(port, layout, profile, bridge_scope, memo, force);
    } else {
        memo.note_ok(KEY_ENV, "当前客户端不是 Codex，跳过".to_string());
        memo.note_ok(KEY_DAEMON, "当前客户端不是 Codex，跳过".to_string());
        memo.note_ok(KEY_BRIDGE, "当前客户端不是 Codex，跳过".to_string());
        memo.note_ok(KEY_DESKTOP, "当前客户端不是 Codex，跳过".to_string());
    }

    if memo.may_attempt(KEY_COLA, force) {
        memo.record(KEY_COLA, ensure_cola(config_path.as_deref(), layout));
    }

    if codex {
        if desktop_scope {
            let bridge_ready = !host.uses_bridge() || memo.is_ready(KEY_BRIDGE);
            let services_ready = memo.is_ready(KEY_DAEMON) && bridge_ready;
            maintain_env(mode, port, services_ready, memo, force);
        } else if !host.supports_desktop() {
            memo.note_ok(
                KEY_ENV,
                format!(
                    "{} 共享 Codex daemon 直接使用 AF_UNIX 控制套接字，不管理 Desktop 传输环境变量",
                    host.label()
                ),
            );
        } else {
            memo.note_ok(
                KEY_ENV,
                format!("{} 画像不管理 Desktop 传输环境变量", profile.as_str()),
            );
        }
        supervise_desktop(mode, port, profile, desktop_scope, daemon_socket.as_deref(), memo);
    }
}

async fn supervise_daemon(daemon_start_allowed: bool, memo: &mut Memo, force: bool) {
    if !memo.may_attempt(KEY_DAEMON, force) {
        return;
    }
    let result = ensure_daemon(daemon_start_allowed).await;
    let ready = result
        .as_ref()
        .is_ok_and(|detail| !detail.contains("start_server = never"));
    memo.record(KEY_DAEMON, result);
    memo.set_ready(KEY_DAEMON, ready);
}

fn supervise_bridge(
    port: u16,
    layout: &StateLayout,
    profile: InstallationProfile,
    desktop_scope: bool,
    memo: &mut Memo,
    force: bool,
) {
    if desktop_scope {
        if memo.may_attempt(KEY_BRIDGE, force) {
            memo.record(KEY_BRIDGE, ensure_bridge(port, layout));
        }
        return;
    }
    let skipped = if !platform::host_platform().supports_desktop() {
        format!(
            "{} 共享 Codex daemon 拓扑不需要 Desktop bridge（直连 AF_UNIX 控制套接字）",
            platform::host_platform().label()
        )
    } else if !platform::host_platform().uses_bridge() {
        format!(
            "{} 直接通过 AF_UNIX 控制套接字连接共享 daemon，不需要 Desktop bridge",
            platform::host_platform().label()
        )
    } else {
        format!("{} 画像不启动 Desktop bridge", profile.as_str())
    };
    if !matches!(
        platform::bridge_listener(port, &layout.companion_bridge_pid()),
        platform::BridgeListener::Owned(_)
    ) {
        memo.note_ok(KEY_BRIDGE, skipped);
        return;
    }
    if !memo.may_attempt(KEY_BRIDGE, force) {
        return;
    }
    match stop_bridge(layout) {
        Ok(Some(pid)) => memo.note_ok(
            KEY_BRIDGE,
            format!(
                "{} 画像：已停止不需要的 Desktop bridge (PID {pid})",
                profile.as_str()
            ),
        ),
        Ok(None) => memo.note_ok(KEY_BRIDGE, skipped),
        Err(error) => memo.record(KEY_BRIDGE, Err(error.to_string())),
    }
}

fn supervise_desktop(
    mode: Mode,
    port: u16,
    profile: InstallationProfile,
    desktop_scope: bool,
    daemon_socket: Option<&Path>,
    memo: &mut Memo,
) {
    if !desktop_scope {
        let detail = if !platform::host_platform().supports_desktop() {
            format!(
                "{} 不支持 ChatGPT Desktop；共享 Codex daemon 通过 AF_UNIX 控制套接字直连",
                platform::host_platform().label()
            )
        } else {
            format!("{} 画像不使用 ChatGPT Desktop 拓扑", profile.as_str())
        };
        memo.note_ok(KEY_DESKTOP, detail);
        return;
    }
    let desktop = installation::detect_desktop();
    let topology = platform::desktop_topology(port, daemon_socket);
    let detail = if mode == Mode::Shared && !topology.embedded.is_empty() {
        format!(
            "ChatGPT Desktop 正在使用内嵌 app-server（{}）——完全退出后运行 `cola companion desktop`",
            topology
                .embedded
                .iter()
                .map(|child| format!("PID {}", child.pid))
                .collect::<Vec<_>>()
                .join("、")
        )
    } else {
        topology::desktop_detail(
            platform::host_platform(),
            mode,
            &topology,
            port,
            &desktop,
            profile,
        )
    };
    memo.note_ok(KEY_DESKTOP, detail);
}

fn desktop_scope(profile: InstallationProfile, desktop_detection_failed: bool) -> bool {
    desktop_detection_failed || profile.uses_desktop()
}

fn clear_unsafe_shared_env(
    mode: Mode,
    port: u16,
    bridge_required: bool,
    layout: &StateLayout,
    memo: &mut Memo,
    force: bool,
) {
    let ready_key = if bridge_required { KEY_BRIDGE } else { KEY_DAEMON };
    if mode != Mode::Shared || memo.is_ready(ready_key) || !memo.may_attempt(KEY_ENV, force) {
        return;
    }
    if bridge_required {
        let listener = platform::bridge_listener(port, &layout.companion_bridge_pid());
        if !bridge_clear_required(listener) {
            return;
        }
    }
    let clear = platform::env_action(Mode::Standalone, port);
    let observation = platform::read_managed_env(&clear);
    let state = topology::env_status(Mode::Standalone, &clear, observation);
    if matches!(state.state.as_str(), "applied" | "unsupported") {
        return;
    }
    let result = platform::apply_env(&clear)
        .map(|_| "共享服务未就绪，共享环境变量未启用".to_string())
        .map_err(|error| error.to_string());
    memo.record(KEY_ENV, result);
}

/// The fail-safe env clear is only needed when an unknown/foreign listener
/// owns the bridge port: an absent port has no listener to mislead Desktop,
/// and an owned bridge is the supervisor's own. Avoiding the extra PowerShell
/// round-trip keeps fresh-login startup fast.
fn bridge_clear_required(listener: platform::BridgeListener) -> bool {
    matches!(listener, platform::BridgeListener::Foreign(_))
}

fn maintain_env(mode: Mode, port: u16, services_ready: bool, memo: &mut Memo, force: bool) {
    let action = platform::effective_env_action_for(platform::host_platform(), mode, port, services_ready);
    let observation = platform::read_managed_env(&action);
    let current = topology::env_status(mode, &action, observation);
    if matches!(current.state.as_str(), "applied" | "unsupported") {
        let detail = if mode == Mode::Shared && !services_ready {
            "共享服务未就绪，共享环境变量未启用".to_string()
        } else {
            current.detail
        };
        memo.record(KEY_ENV, Ok(detail));
        return;
    }
    if !memo.may_attempt(KEY_ENV, force) {
        return;
    }
    let detail = if mode == Mode::Shared && !services_ready {
        "共享服务未就绪，共享环境变量未启用".to_string()
    } else {
        match &action {
            platform::EnvAction::Unsupported => {
                format!("当前平台不管理 Desktop 共享环境变量（mode = {}）", mode.as_str())
            }
            platform::EnvAction::Set { name, value } => format!("{name}={value}"),
            platform::EnvAction::Unset { name } => format!("{name} 未设置（standalone 模式）"),
        }
    };
    let result = platform::apply_env(&action)
        .map(|_| detail)
        .map_err(|error| error.to_string());
    memo.record(KEY_ENV, result);
}

fn daemon_start_allowed(active: Option<&crate::config::ActiveClient>) -> bool {
    active
        .and_then(|active| active.codex())
        .is_some_and(|settings| settings.connection.start_server.spawns_when_needed())
}

async fn ensure_daemon(allow_start: bool) -> Result<String, String> {
    let environment = crate::codex::discovery::Environment::from_env()
        .map_err(|error| format!("CODEX_HOME 环境无效：{error}"))?;
    let discovery = crate::codex::discovery::discover(&environment)
        .await
        .map_err(|error| error.to_string())?;
    match discovery.daemon {
        crate::codex::discovery::DaemonState::Running(daemon) => {
            let version = daemon
                .info
                .as_ref()
                .and_then(|info| info.app_server_version.as_deref())
                .map(|version| format!("（app-server {version}）"))
                .unwrap_or_default();
            Ok(format!("运行中：{}{version}", daemon.socket.display()))
        }
        crate::codex::discovery::DaemonState::Absent { evidence } => {
            if !allow_start {
                return Ok(format!(
                    "{evidence}（start_server = never，companion 不启动 daemon）"
                ));
            }
            let started = crate::codex::discovery::start(&environment)
                .await
                .map_err(|error| format!("{evidence}；启动失败：{error}"))?;
            Ok(format!("已启动：{}", started.daemon.socket.display()))
        }
    }
}

fn ensure_bridge(port: u16, layout: &StateLayout) -> Result<String, String> {
    let exe =
        crate::update::current_exe_path().map_err(|error| format!("无法定位 cola 可执行文件：{error}"))?;
    ensure_bridge_from(port, layout, &exe, platform::spawn_hidden)
}

fn ensure_bridge_from(
    port: u16,
    layout: &StateLayout,
    exe: &Path,
    spawn: impl Fn(&Path, &[String], Option<&Path>) -> std::io::Result<u32>,
) -> Result<String, String> {
    let pid_file = layout.companion_bridge_pid();
    match platform::bridge_listener(port, &pid_file) {
        platform::BridgeListener::Owned(pid) => {
            return Ok(format!("运行中 (PID {pid})：127.0.0.1:{port}"));
        }
        platform::BridgeListener::Foreign(detail) => {
            return Err(format!(
                "端口 {port} 已被其他进程占用（{detail}）；停止该进程后重试"
            ));
        }
        platform::BridgeListener::Absent => {}
    }
    let args = vec![
        platform::COMPANION_MARKER_ARG.to_string(),
        std::process::id().to_string(),
        "companion".to_string(),
        "bridge".to_string(),
        "--port".to_string(),
        port.to_string(),
    ];
    let _pid = spawn(exe, &args, None).map_err(|error| format!("启动 bridge 失败：{error}"))?;
    if !wait_until(READY_TIMEOUT, || {
        matches!(
            platform::bridge_listener(port, &pid_file),
            platform::BridgeListener::Owned(_)
        )
    }) {
        return Err(format!(
            "bridge 在 {} 秒内未由 companion 监听 127.0.0.1:{port}",
            READY_TIMEOUT.as_secs()
        ));
    }
    let pid = bridge_owned_pid(port, platform::bridge_listener(port, &pid_file))?;
    Ok(format!("端口原先未监听，已启动 (PID {pid})：127.0.0.1:{port}"))
}

fn bridge_owned_pid(port: u16, listener: platform::BridgeListener) -> Result<i32, String> {
    match listener {
        platform::BridgeListener::Owned(pid) => Ok(pid),
        platform::BridgeListener::Foreign(detail) => Err(format!(
            "端口 {port} 已被其他进程占用（{detail}）；停止该进程后重试"
        )),
        platform::BridgeListener::Absent => Err(format!("bridge 未监听 127.0.0.1:{port}")),
    }
}

struct ColaLaunch<'a> {
    layout: &'a StateLayout,
    config_path: Option<&'a Path>,
    exe: &'a Path,
}

fn ensure_cola(config_path: Option<&Path>, layout: &StateLayout) -> Result<String, String> {
    let exe =
        crate::update::current_exe_path().map_err(|error| format!("无法定位 cola 可执行文件：{error}"))?;
    ensure_cola_from(
        ColaLaunch {
            layout,
            config_path,
            exe: &exe,
        },
        crate::lock_state,
        platform::spawn_hidden,
    )
}

fn ensure_cola_from(
    launch: ColaLaunch<'_>,
    lock_state: impl Fn() -> crate::LockState,
    spawn: impl Fn(&Path, &[String], Option<&Path>) -> std::io::Result<u32>,
) -> Result<String, String> {
    let previous = lock_state();
    if let crate::LockState::Held(pid) = previous {
        let _ = std::fs::remove_file(launch.layout.companion_cola_pid());
        return Ok(format!("运行中 (PID {pid})"));
    }
    let reason = match previous {
        crate::LockState::Stale(pid) => format!("旧实例 PID {pid} 已退出"),
        crate::LockState::Foreign(pid) => format!("单例锁指向外来进程 PID {pid}"),
        crate::LockState::Malformed => "单例锁文件损坏".to_string(),
        _ => "未运行".to_string(),
    };
    let pid_file = launch.layout.companion_cola_pid();
    if let Some(pid) = state::lock_owner(&pid_file) {
        if crate::process::alive(pid) && crate::is_cola_process(pid) {
            return Err(format!("cola (PID {pid}) 仍在启动但未取得单例锁"));
        }
        let _ = std::fs::remove_file(&pid_file);
    }
    let mut args = vec![
        platform::COMPANION_MARKER_ARG.to_string(),
        std::process::id().to_string(),
    ];
    if let Some(path) = launch.config_path {
        args.push("--config".to_string());
        args.push(path.display().to_string());
    }
    let spawned = spawn(launch.exe, &args, None).map_err(|error| format!("启动 cola 失败：{error}"))?;
    state::write_pid_file(&pid_file, spawned as i32)
        .map_err(|error| format!("写入 companion-cola.pid 失败：{error}"))?;
    if wait_until(READY_TIMEOUT, || {
        matches!(lock_state(), crate::LockState::Held(_))
    }) {
        let _ = std::fs::remove_file(&pid_file);
        match lock_state() {
            crate::LockState::Held(pid) => Ok(format!("已启动 (PID {pid})，原因：{reason}")),
            _ => Ok(format!("已启动，原因：{reason}")),
        }
    } else {
        Err(format!("cola 在 {} 秒内未取得单例锁", READY_TIMEOUT.as_secs()))
    }
}

fn wait_until(timeout: Duration, predicate: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if predicate() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Stop the companion supervisor and bridge (if any). `cola stop` /
/// `autostart disable` call this before stopping cola so the supervisor does
/// not revive it.
pub(crate) fn stop_runtime() -> anyhow::Result<()> {
    stop_runtime_at(&StateLayout::default())
}

fn stop_runtime_at(layout: &StateLayout) -> anyhow::Result<()> {
    let supervisor_pid = state::supervisor_pid(layout);
    let had_supervisor = supervisor_pid.is_some();
    if let Some(pid) = supervisor_pid {
        stop_pid(pid, "companion supervisor")?;
        let _ = std::fs::remove_file(layout.companion_lock());
        println!("已停止 companion supervisor (PID {pid})");
    }
    if let Some(pid) = stop_bridge(layout)? {
        println!("已停止 companion bridge (PID {pid})");
    }
    if let Some(pid) = stop_spawned_cola(layout)? {
        println!("已停止 companion 启动的 cola (PID {pid})");
    }
    let initial = platform::marked_helper_pids(supervisor_pid);
    if had_supervisor || !initial.is_empty() {
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            let lock_holder = match crate::lock_state() {
                crate::LockState::Held(holder) => Some(holder),
                _ => None,
            };
            for pid in platform::marked_helper_pids(supervisor_pid) {
                // A cola that already owns the Singleton Lock is the caller's
                // to stop (or keep, when the stop prompt was declined); only
                // reap helpers still in their startup window here.
                if lock_holder == Some(pid) {
                    continue;
                }
                if crate::process::alive(pid) {
                    stop_pid(pid, "companion helper")?;
                    println!("已停止 companion helper (PID {pid})");
                }
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    Ok(())
}

fn stop_spawned_cola(layout: &StateLayout) -> anyhow::Result<Option<i32>> {
    let path = layout.companion_cola_pid();
    let Some(pid) = state::lock_owner(&path) else {
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
        return Ok(None);
    };
    let lock_holder = match crate::lock_state() {
        crate::LockState::Held(holder) => Some(holder),
        _ => None,
    };
    if lock_holder == Some(pid) {
        let _ = std::fs::remove_file(&path);
        return Ok(None);
    }
    if !crate::process::alive(pid) || !crate::is_cola_process(pid) {
        let _ = std::fs::remove_file(&path);
        return Ok(None);
    }
    stop_pid(pid, "companion 启动的 cola")?;
    let _ = std::fs::remove_file(&path);
    Ok(Some(pid))
}

/// Stop one companion-owned PID. A terminate failure caused by the process
/// already exiting is not an error: the liveness check and the signal race by
/// definition, and `cola stop` must still reach cola.
fn stop_pid(pid: i32, label: &str) -> anyhow::Result<()> {
    if let Err(error) = platform::terminate(pid)
        && !platform::wait_dead(pid, Duration::from_millis(500))
    {
        return Err(anyhow::anyhow!("停止 {label} (PID {pid}) 失败：{error}"));
    }
    if !platform::wait_dead(pid, STOP_TIMEOUT) {
        let _ = crate::process::force_kill(pid);
        if !platform::wait_dead(pid, STOP_TIMEOUT) {
            anyhow::bail!("{label} (PID {pid}) 未能停止");
        }
    }
    Ok(())
}

fn stop_bridge(layout: &StateLayout) -> anyhow::Result<Option<i32>> {
    let path = layout.companion_bridge_pid();
    let Some(pid) = state::lock_owner(&path) else {
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
        return Ok(None);
    };
    if !crate::process::alive(pid) || !platform::is_bridge_process(pid) {
        let _ = std::fs::remove_file(&path);
        return Ok(None);
    }
    stop_pid(pid, "companion bridge")?;
    let _ = std::fs::remove_file(&path);
    Ok(Some(pid))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_newer_state_file_keeps_cola_only_supervision() {
        assert!(matches!(
            cycle_mode(Err(anyhow::anyhow!("newer version"))),
            CycleMode::ColaOnly(_)
        ));
        assert!(matches!(
            cycle_mode(Ok(Mode::Shared)),
            CycleMode::Full(Mode::Shared)
        ));
    }

    #[tokio::test]
    async fn shutdown_interrupts_an_in_flight_cycle_or_interval() {
        let shutdown = async {
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let stopped = tokio::time::timeout(
            Duration::from_secs(1),
            wait_or_shutdown(std::future::pending::<()>(), shutdown),
        )
        .await
        .expect("shutdown must interrupt a slow cycle");
        assert!(stopped);
        assert!(!wait_or_shutdown(async {}, std::future::pending::<()>()).await);
    }

    #[test]
    fn unreadable_mode_still_supervises_the_non_desktop_codex_daemon() {
        assert!(cola_only_starts_daemon(platform::HostPlatform::Linux, true));
        assert!(!cola_only_starts_daemon(platform::HostPlatform::Linux, false));
        assert!(!cola_only_starts_daemon(platform::HostPlatform::Windows, true));
        assert!(!cola_only_starts_daemon(platform::HostPlatform::Macos, true));
    }

    #[test]
    fn bridge_start_result_requires_an_owned_listener() {
        assert_eq!(bridge_owned_pid(4500, platform::BridgeListener::Owned(7)), Ok(7));
        assert!(bridge_owned_pid(4500, platform::BridgeListener::Absent).is_err());
        assert!(bridge_owned_pid(4500, platform::BridgeListener::Foreign("PID 9".into())).is_err());
    }

    #[test]
    fn start_server_never_keeps_the_daemon_attach_only() {
        use crate::config::{ActiveClient, ClientKind, ClientSettings, CodexConfig, ServerStartPolicy};
        let with_policy = |start_server| ActiveClient {
            id: "codex".to_string(),
            kind: ClientKind::Codex,
            settings: ClientSettings::Codex(CodexConfig {
                connection: crate::config::CodexConnectionOptions { start_server },
                ..CodexConfig::default()
            }),
        };
        assert!(!daemon_start_allowed(Some(&with_policy(
            ServerStartPolicy::Never
        ))));
        assert!(daemon_start_allowed(Some(&with_policy(ServerStartPolicy::Auto))));
        assert!(daemon_start_allowed(Some(&with_policy(ServerStartPolicy::Eager))));
        assert!(!daemon_start_allowed(None));
    }

    #[cfg(unix)]
    #[allow(clippy::zombie_processes)] // the caller owns and reaps the returned Child
    fn spawn_fake_named(link: &Path, script: &str, extra: &[&str]) -> std::process::Child {
        let _ = std::fs::remove_file(link);
        std::os::unix::fs::symlink("/bin/sh", link).expect("symlink sh");
        let mut command = std::process::Command::new(link);
        command
            .args(["-c", script])
            .args(extra)
            .env(platform::SUPERVISOR_ENV, std::process::id().to_string())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let child = command.spawn().expect("spawn fake");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let visible = crate::process::cmd(child.id() as i32)
                .is_some_and(|cmd| cmd.iter().any(|arg| arg.contains("cola")));
            if visible {
                return child;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("fake cola process never became visible");
    }

    #[cfg(unix)]
    #[test]
    fn stop_runtime_reaps_a_spawned_cola_before_it_takes_the_singleton_lock() {
        let home = tempfile::tempdir().unwrap();
        let layout = StateLayout::for_home(home.path());
        let link = home.path().join("cola");
        let mut supervisor = spawn_fake_named(&link, "read _line", &["companion", "run"]);
        let mut cola = spawn_fake_named(&link, "read _line", &[]);
        let _ = platform::marked_helper_pids(None); // settle sysinfo visibility in this process
        std::fs::create_dir_all(home.path().join(".cola")).unwrap();
        std::fs::write(layout.companion_lock(), format!("{}\n", supervisor.id())).unwrap();
        for _ in 0..200 {
            if state::supervisor_pid(&layout) == Some(supervisor.id() as i32) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(state::supervisor_pid(&layout), Some(supervisor.id() as i32));
        for _ in 0..200 {
            if crate::is_cola_process(cola.id() as i32)
                && platform::marked_helper_pids(Some(supervisor.id() as i32)).contains(&(cola.id() as i32))
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            platform::marked_helper_pids(Some(supervisor.id() as i32)).contains(&(cola.id() as i32)),
            "spawned cola is visible only through the supervisor marker before its pid file"
        );
        assert!(
            !layout.companion_cola_pid().exists(),
            "no companion-cola.pid was written yet"
        );

        stop_runtime_at(&layout).expect("stop companion runtime");

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline
            && (supervisor.try_wait().unwrap().is_none() || cola.try_wait().unwrap().is_none())
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            supervisor.try_wait().unwrap().is_some(),
            "companion supervisor stopped"
        );
        assert!(cola.try_wait().unwrap().is_some(), "spawned cola stopped");
    }

    #[test]
    fn supervision_scope_follows_the_installation_profile() {
        assert!(desktop_scope(InstallationProfile::DesktopOnly, false));
        assert!(desktop_scope(InstallationProfile::Both, false));
        assert!(desktop_scope(InstallationProfile::Unknown, false));
        for profile in [InstallationProfile::CliOnly, InstallationProfile::None] {
            assert!(
                !desktop_scope(profile, false),
                "{} must not start Desktop supervision",
                profile.as_str()
            );
            assert!(
                desktop_scope(profile, true),
                "a failed Desktop detection must not tear down an existing Desktop transport"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn cli_only_supervision_stops_an_orphaned_owned_bridge() {
        let home = tempfile::tempdir().unwrap();
        let layout = StateLayout::for_home(home.path());
        let listener = bridge::bind(0).expect("owned bridge listener");
        let port = listener.local_addr().unwrap().port();
        let link = home.path().join("cola");
        let mut bridge = spawn_fake_named(&link, "read _line", &["companion", "bridge"]);
        state::write_pid_file(&layout.companion_bridge_pid(), bridge.id() as i32).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !platform::is_bridge_process(bridge.id() as i32) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(platform::is_bridge_process(bridge.id() as i32));

        let mut memo = Memo::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            supervise_bridge(
                port,
                &layout,
                InstallationProfile::CliOnly,
                false,
                &mut memo,
                true,
            );
            let detail = memo.last.get(KEY_BRIDGE).expect("bridge detail noted");
            if detail.contains("已停止不需要的 Desktop bridge") {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the owned bridge was not stopped: {detail}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!layout.companion_bridge_pid().exists(), "pid file removed");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && bridge.try_wait().unwrap().is_none() {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(bridge.try_wait().unwrap().is_some(), "bridge process stopped");
        drop(listener);
    }

    #[test]
    fn backoff_gates_a_failed_component_until_its_retry_time() {
        let mut memo = Memo::default();
        assert!(memo.may_attempt(KEY_BRIDGE, false));
        memo.record(KEY_BRIDGE, Err("bind failed".to_string()));
        assert!(!memo.may_attempt(KEY_BRIDGE, false));
        assert!(memo.may_attempt(KEY_BRIDGE, true));
        let retry = memo.retry.get(KEY_BRIDGE).unwrap();
        assert_eq!(retry.failures, 1);
        assert!(retry.next_at.is_some());
    }

    #[test]
    fn success_resets_the_retry_state() {
        let mut memo = Memo::default();
        memo.record(KEY_COLA, Err("not running".to_string()));
        memo.record(KEY_COLA, Ok("running".to_string()));
        let retry = memo.retry.get(KEY_COLA).unwrap();
        assert_eq!(retry.failures, 0);
        assert!(retry.next_at.is_none());
    }
    #[test]
    fn bridge_clear_is_needed_only_for_a_foreign_listener() {
        assert!(!bridge_clear_required(platform::BridgeListener::Absent));
        assert!(!bridge_clear_required(platform::BridgeListener::Owned(7)));
        assert!(bridge_clear_required(platform::BridgeListener::Foreign(
            "PID 9".into()
        )));
    }

    #[test]
    fn ensure_bridge_from_refuses_a_foreign_listener_without_spawning() {
        let listener = bridge::bind(0).expect("foreign listener");
        let port = listener.local_addr().unwrap().port();
        let home = tempfile::tempdir().unwrap();
        let layout = StateLayout::for_home(home.path());
        let spawned = std::cell::Cell::new(false);
        let error = ensure_bridge_from(port, &layout, Path::new("cola"), |_, _, _| {
            spawned.set(true);
            Ok(99)
        })
        .expect_err("foreign listener must refuse");
        assert!(error.contains("被其他进程占用"), "{error}");
        assert!(!spawned.get(), "a foreign listener must not spawn a bridge");
    }

    #[test]
    fn ensure_bridge_from_surfaces_spawn_failure() {
        let listener = bridge::bind(0).expect("ephemeral port");
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let deadline = Instant::now() + Duration::from_secs(2);
        while bridge::listening(port) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let home = tempfile::tempdir().unwrap();
        let layout = StateLayout::for_home(home.path());
        let error = ensure_bridge_from(port, &layout, Path::new("cola"), |_, _, _| {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "missing bridge binary",
            ))
        })
        .expect_err("spawn failure must be reported");
        assert!(error.contains("启动 bridge 失败"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn ensure_bridge_from_spawns_the_expected_command_and_returns_owned_pid() {
        let probe = bridge::bind(0).expect("ephemeral port");
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let deadline = Instant::now() + Duration::from_secs(2);
        while bridge::listening(port) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let home = tempfile::tempdir().unwrap();
        let layout = StateLayout::for_home(home.path());
        let link = home.path().join("cola");
        let args_seen = std::cell::RefCell::new(Vec::new());
        let child_slot = std::cell::RefCell::new(None);
        let held_listener = std::sync::Arc::new(std::sync::Mutex::new(None));
        let listener_slot = std::sync::Arc::clone(&held_listener);
        let result = ensure_bridge_from(port, &layout, &link, |program, args, _cwd| {
            assert_eq!(program, link.as_path());
            args_seen.borrow_mut().push(args.to_vec());
            let listener = bridge::bind(port).expect("fake bridge binds its port");
            *listener_slot.lock().unwrap() = Some(listener);
            let child = spawn_fake_named(&link, "read _line", &["companion", "bridge"]);
            let id = child.id();
            state::write_pid_file(&layout.companion_bridge_pid(), id as i32).unwrap();
            *child_slot.borrow_mut() = Some(child);
            Ok(id)
        })
        .expect("owned bridge starts");
        assert!(result.contains("127.0.0.1"), "{result}");
        assert_eq!(
            args_seen.into_inner(),
            vec![vec![
                platform::COMPANION_MARKER_ARG.to_string(),
                std::process::id().to_string(),
                "companion".to_string(),
                "bridge".to_string(),
                "--port".to_string(),
                port.to_string(),
            ]]
        );
        if let Some(mut child) = child_slot.into_inner() {
            let _ = child.kill();
            let _ = child.wait();
        }
        held_listener.lock().unwrap().take();
    }

    #[test]
    fn ensure_cola_from_spawns_with_config_and_reports_the_lock_owner() {
        let home = tempfile::tempdir().unwrap();
        let layout = StateLayout::for_home(home.path());
        let exe = home.path().join("cola");
        let config = home.path().join("cola.toml");
        let calls = std::cell::Cell::new(0);
        let lock_state = || {
            if calls.get() == 0 {
                calls.set(1);
                crate::LockState::Absent
            } else {
                crate::LockState::Held(123)
            }
        };
        let spawned = std::cell::RefCell::new(Vec::new());
        let result = ensure_cola_from(
            ColaLaunch {
                layout: &layout,
                config_path: Some(&config),
                exe: &exe,
            },
            lock_state,
            |program, args, _cwd| {
                spawned.borrow_mut().push((program.to_path_buf(), args.to_vec()));
                Ok(123)
            },
        )
        .expect("cola starts");
        assert!(result.contains("已启动 (PID 123)"), "{result}");
        assert_eq!(
            spawned.into_inner(),
            vec![(
                exe,
                vec![
                    platform::COMPANION_MARKER_ARG.to_string(),
                    std::process::id().to_string(),
                    "--config".to_string(),
                    config.display().to_string(),
                ],
            )]
        );
        assert!(!layout.companion_cola_pid().exists());
    }

    #[test]
    fn ensure_cola_from_reports_an_existing_lock_holder_without_spawning() {
        let home = tempfile::tempdir().unwrap();
        let layout = StateLayout::for_home(home.path());
        let exe = home.path().join("cola");
        let result = ensure_cola_from(
            ColaLaunch {
                layout: &layout,
                config_path: None,
                exe: &exe,
            },
            || crate::LockState::Held(77),
            |_, _, _| panic!("a running cola must not be spawned again"),
        )
        .expect("running cola reported");
        assert!(result.contains("运行中 (PID 77)"), "{result}");
    }

    #[test]
    fn ensure_cola_from_surfaces_spawn_failure() {
        let home = tempfile::tempdir().unwrap();
        let layout = StateLayout::for_home(home.path());
        let exe = home.path().join("cola");
        let error = ensure_cola_from(
            ColaLaunch {
                layout: &layout,
                config_path: None,
                exe: &exe,
            },
            || crate::LockState::Absent,
            |_, _, _| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "missing cola binary",
                ))
            },
        )
        .expect_err("spawn failure reported");
        assert!(error.contains("启动 cola 失败"), "{error}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn repair_skips_when_a_live_supervisor_holds_the_lock() {
        let home = tempfile::tempdir().unwrap();
        let layout = StateLayout::for_home(home.path());
        let link = home.path().join("cola");
        let mut supervisor = spawn_fake_named(&link, "read _line", &["companion", "run"]);
        std::fs::create_dir_all(home.path().join(".cola")).unwrap();
        std::fs::write(layout.companion_lock(), format!("{}\n", supervisor.id())).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && state::supervisor_pid(&layout) != Some(supervisor.id() as i32) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(state::supervisor_pid(&layout), Some(supervisor.id() as i32));

        let ran = repair_at(&layout, None).await.expect("repair decision");

        assert!(!ran, "repair must not race a live supervisor");
        let _ = supervisor.kill();
        let _ = supervisor.wait();
    }
}
