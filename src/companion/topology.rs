//! Read-only companion topology and its doctor checks. Gathering touches the
//! OS/daemon; rendering and the doctor decision are pure over the snapshot.

use serde::Serialize;

use crate::codex::discovery;
use crate::codex::installation::{
    self, CliSource, DesktopInstallation, InstallationCheckFacts, InstallationInfo, InstallationProfile,
    SelectedCliReport,
};
use crate::config::{self, ClientKind, Config};
use crate::status::Check;

use super::bridge;
use super::platform::{self, DesktopProcess, DesktopTopology, EmbeddedChild, EnvAction, EnvObservation};
use super::state::{self, Mode};

#[derive(Debug, Clone, Serialize)]
pub(crate) struct CompanionStatus {
    pub version: String,
    pub platform: platform::HostPlatform,
    pub mode: String,
    pub mode_error: Option<String>,
    pub bridge_url: String,
    pub log_path: String,
    pub config_path: Option<String>,
    pub config_ok: bool,
    pub client: ClientInfo,
    pub env: EnvStatus,
    pub supervisor: SupervisorInfo,
    pub daemon: DaemonInfo,
    pub bridge: ComponentInfo,
    pub cola: ComponentInfo,
    pub desktop: DesktopInfo,
    pub installation: InstallationInfo,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ClientInfo {
    pub id: Option<String>,
    pub kind: Option<String>,
    pub codex: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct EnvStatus {
    pub key: Option<String>,
    pub expected: Option<String>,
    pub actual: Option<String>,
    pub applied: Option<bool>,
    pub state: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SupervisorInfo {
    pub registered: Option<bool>,
    pub binary: Option<String>,
    pub launches_companion: Option<bool>,
    pub pid: Option<i32>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ComponentInfo {
    pub state: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct DaemonInfo {
    pub state: String,
    pub detail: String,
    pub socket: Option<String>,
    pub app_server_version: Option<String>,
    pub managed_codex_version: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct DesktopInfo {
    pub installed: bool,
    pub package_version: Option<String>,
    pub bundle_path: Option<String>,
    pub bundle_version: Option<String>,
    pub runtime_error: Option<String>,
    pub query_error: Option<String>,
    pub processes: Vec<DesktopProcess>,
    pub embedded: Vec<EmbeddedChild>,
    pub connections: Option<Vec<i32>>,
    pub attached: Option<bool>,
    pub detail: String,
}

pub(crate) async fn gather(explicit_config: Option<&str>, port: u16) -> CompanionStatus {
    let layout = crate::state::StateLayout::default();
    let config_path = config::resolve_path_from_env(explicit_config);
    let loaded = config_path.as_deref().map(config::load);
    let config_ok = matches!(&loaded, Some(Ok(_)));
    let cfg = loaded.and_then(Result::ok);
    let client = client_info(cfg.as_ref());
    let host = platform::host_platform();
    let (mode, mode_error) = match state::load_mode(&layout) {
        Ok(mode) => (mode, None),
        Err(error) => (Mode::Shared, Some(error.to_string())),
    };
    let desktop_install = installation::detect_desktop();
    let environment = discovery::Environment::from_env().ok();
    let cli_installed = environment
        .as_ref()
        .map(installation::cli_installed)
        .unwrap_or_else(installation::path_cli_installed);
    let profile = if desktop_install.query_error.is_some() {
        InstallationProfile::Unknown
    } else {
        InstallationProfile::from_installed(desktop_install.installed, cli_installed)
    };
    let env = gather_env(host, mode, port, profile, mode_error.as_deref());
    let supervisor = SupervisorInfo {
        registered: crate::autostart::is_registered(),
        binary: crate::autostart::supervisor_binary_path().map(|path| path.display().to_string()),
        launches_companion: crate::autostart::supervisor_launches_companion(),
        pid: super::running_supervisor_pid(),
    };
    let (daemon, daemon_reported) = daemon_info(environment.as_ref()).await;
    let installation_info = InstallationInfo {
        profile,
        cli_installed,
        selected_cli: gather_selected_cli(environment.as_ref(), daemon_reported.as_ref()),
    };
    let bridge = gather_bridge(host, port, &layout, profile);
    let cola = cola_info(crate::lock_state());
    let daemon_socket = environment.as_ref().map(discovery::Environment::socket);
    let desktop = gather_desktop(
        host,
        mode,
        port,
        daemon_socket.as_deref(),
        &desktop_install,
        profile,
    );
    CompanionStatus {
        version: crate::version::display_version(),
        platform: host,
        mode: match mode_error {
            Some(_) => "unsupported".to_string(),
            None if !host.supports_desktop() => "not-applicable".to_string(),
            None => mode.as_str().to_string(),
        },
        mode_error,
        bridge_url: if host.uses_bridge() {
            bridge::shared_url(port)
        } else {
            String::new()
        },
        log_path: layout.companion_log().display().to_string(),
        config_path: config_path.map(|path| path.display().to_string()),
        config_ok,
        client,
        env,
        supervisor,
        daemon,
        bridge,
        cola,
        desktop,
        installation: installation_info,
    }
}

fn gather_env(
    host: platform::HostPlatform,
    mode: Mode,
    port: u16,
    profile: InstallationProfile,
    mode_error: Option<&str>,
) -> EnvStatus {
    if let Some(error) = mode_error {
        return EnvStatus {
            key: None,
            expected: None,
            actual: None,
            applied: None,
            state: "unsupported".to_string(),
            detail: format!("companion 状态文件不可用：{error}"),
        };
    }
    if !host.supports_desktop() {
        return EnvStatus {
            key: None,
            expected: None,
            actual: None,
            applied: None,
            state: "skipped".to_string(),
            detail: format!(
                "{} 共享 Codex daemon 直接使用 AF_UNIX 控制套接字，不管理 Desktop 传输环境变量",
                host.label()
            ),
        };
    }
    if !profile.uses_desktop() {
        return EnvStatus {
            key: None,
            expected: None,
            actual: None,
            applied: None,
            state: "skipped".to_string(),
            detail: format!("{} 画像不管理 Desktop 传输环境变量", profile.as_str()),
        };
    }
    let action = platform::env_action_for(host, mode, port);
    let observation = platform::read_managed_env(&action);
    env_status(mode, &action, observation)
}

fn gather_bridge(
    host: platform::HostPlatform,
    port: u16,
    layout: &crate::state::StateLayout,
    profile: InstallationProfile,
) -> ComponentInfo {
    if !host.supports_desktop() {
        return ComponentInfo {
            state: "skipped".to_string(),
            detail: format!(
                "{} 共享 Codex daemon 拓扑不需要 Desktop bridge（直连 AF_UNIX 控制套接字）",
                host.label()
            ),
        };
    }
    if !host.uses_bridge() {
        return ComponentInfo {
            state: "skipped".to_string(),
            detail: format!(
                "{} 直接通过 AF_UNIX 控制套接字连接共享 daemon，不需要 Desktop bridge",
                host.label()
            ),
        };
    }
    if !profile.uses_desktop() {
        return ComponentInfo {
            state: "skipped".to_string(),
            detail: format!("{} 画像不使用 Desktop bridge", profile.as_str()),
        };
    }
    let exposed = platform::exposes_beyond_loopback(port);
    let (state, detail) = match platform::bridge_listener(port, &layout.companion_bridge_pid()) {
        platform::BridgeListener::Absent => ("down", format!("127.0.0.1:{port} 未监听")),
        platform::BridgeListener::Owned(_) if exposed == Some(true) => {
            ("exposed", format!("端口 {port} 还监听在非环回地址（不应发生）"))
        }
        platform::BridgeListener::Owned(_) => ("listening", bridge_detail(port, true, exposed)),
        platform::BridgeListener::Foreign(detail) => (
            "foreign",
            format!("端口 {port} 已被其他进程占用（{detail}），不是 companion bridge"),
        ),
    };
    ComponentInfo {
        state: state.to_string(),
        detail,
    }
}

fn gather_selected_cli(
    environment: Option<&discovery::Environment>,
    daemon_reported: Option<&discovery::DaemonInfo>,
) -> Option<SelectedCliReport> {
    environment
        .and_then(|environment| discovery::selected_cli(environment, daemon_reported))
        .map(|(source, path)| selected_cli_report(source, path))
}

fn gather_desktop(
    host: platform::HostPlatform,
    mode: Mode,
    port: u16,
    daemon_socket: Option<&std::path::Path>,
    desktop_install: &DesktopInstallation,
    profile: InstallationProfile,
) -> DesktopInfo {
    let topology = if host.supports_desktop() {
        platform::desktop_topology(port, daemon_socket)
    } else {
        DesktopTopology {
            processes: Vec::new(),
            embedded: Vec::new(),
            connections: None,
            attached: None,
        }
    };
    let bundle_path = desktop_install
        .bundled_binary
        .as_ref()
        .or(desktop_install.bundled_path.as_ref())
        .map(|path| path.display().to_string());
    DesktopInfo {
        installed: desktop_install.installed,
        package_version: desktop_install.package_version.clone(),
        bundle_path,
        bundle_version: desktop_install.bundled_version.clone(),
        runtime_error: desktop_install.runtime_error.clone(),
        query_error: desktop_install.query_error.clone(),
        detail: desktop_detail(host, mode, &topology, port, desktop_install, profile),
        processes: topology.processes,
        embedded: topology.embedded,
        connections: topology.connections,
        attached: topology.attached,
    }
}

fn selected_cli_report(source: CliSource, path: std::path::PathBuf) -> SelectedCliReport {
    let version = installation::cli_version(&path);
    SelectedCliReport {
        source: source.as_str().to_string(),
        path: path.display().to_string(),
        version,
    }
}

fn client_info(cfg: Option<&Config>) -> ClientInfo {
    let active = cfg.and_then(|cfg| cfg.active_client().ok());
    let kind = active.as_ref().map(|active| active.kind.as_str().to_string());
    ClientInfo {
        id: active.as_ref().map(|active| active.id.clone()),
        codex: active
            .as_ref()
            .is_some_and(|active| active.kind == ClientKind::Codex),
        kind,
    }
}

pub(crate) fn env_status(mode: Mode, action: &EnvAction, observation: EnvObservation) -> EnvStatus {
    match action {
        EnvAction::Unsupported => EnvStatus {
            key: None,
            expected: None,
            actual: None,
            applied: None,
            state: "unsupported".to_string(),
            detail: format!("当前平台不管理 Desktop 共享环境变量（mode = {}）", mode.as_str()),
        },
        EnvAction::Set { name, value } => {
            let expected = Some(value.clone());
            match observation {
                EnvObservation::Value(actual) => {
                    let applied = actual == *value;
                    EnvStatus {
                        key: Some(name.to_string()),
                        expected,
                        actual: Some(actual.clone()),
                        applied: Some(applied),
                        state: if applied { "applied" } else { "drift" }.to_string(),
                        detail: if applied {
                            format!("{name}={value}")
                        } else {
                            format!("期望 {name}={value}，实际为 {actual}")
                        },
                    }
                }
                EnvObservation::Absent => EnvStatus {
                    key: Some(name.to_string()),
                    expected,
                    actual: None,
                    applied: Some(false),
                    state: "drift".to_string(),
                    detail: format!("期望 {name}={value}，但用户环境未设置"),
                },
                EnvObservation::Unavailable(reason) => EnvStatus {
                    key: Some(name.to_string()),
                    expected,
                    actual: None,
                    applied: None,
                    state: "unavailable".to_string(),
                    detail: format!("无法读取 {name}：{reason}"),
                },
                EnvObservation::Unsupported => EnvStatus {
                    key: Some(name.to_string()),
                    expected,
                    actual: None,
                    applied: None,
                    state: "unsupported".to_string(),
                    detail: "当前平台不支持读取该环境变量".to_string(),
                },
            }
        }
        EnvAction::Unset { name } => match observation {
            EnvObservation::Absent => EnvStatus {
                key: Some(name.to_string()),
                expected: None,
                actual: None,
                applied: Some(true),
                state: "applied".to_string(),
                detail: format!("{name} 未设置（standalone 模式）"),
            },
            EnvObservation::Value(actual) => EnvStatus {
                key: Some(name.to_string()),
                expected: None,
                actual: Some(actual.clone()),
                applied: Some(false),
                state: "drift".to_string(),
                detail: format!("standalone 模式要求移除 {name}，实际为 {actual}"),
            },
            EnvObservation::Unavailable(reason) => EnvStatus {
                key: Some(name.to_string()),
                expected: None,
                actual: None,
                applied: None,
                state: "unavailable".to_string(),
                detail: format!("无法读取 {name}：{reason}"),
            },
            EnvObservation::Unsupported => EnvStatus {
                key: Some(name.to_string()),
                expected: None,
                actual: None,
                applied: None,
                state: "unsupported".to_string(),
                detail: "当前平台不支持读取该环境变量".to_string(),
            },
        },
    }
}

async fn daemon_info(
    environment: Option<&discovery::Environment>,
) -> (DaemonInfo, Option<discovery::DaemonInfo>) {
    let Some(environment) = environment else {
        let error = discovery::Environment::from_env()
            .err()
            .map(|error| error.to_string())
            .unwrap_or_else(|| "cannot resolve Codex environment".to_string());
        return (
            DaemonInfo {
                state: "error".to_string(),
                detail: error,
                socket: None,
                app_server_version: None,
                managed_codex_version: None,
            },
            None,
        );
    };
    let socket = environment.socket().display().to_string();
    match discovery::discover(environment).await {
        Ok(discovery) => match discovery.daemon {
            discovery::DaemonState::Running(daemon) => {
                let reported = daemon.info.clone();
                let info = daemon.info.as_ref();
                let app_server_version = info.and_then(|info| info.app_server_version.clone());
                let managed_codex_version = info.and_then(|info| info.managed_codex_version.clone());
                let mut detail = format!("运行中：{}", daemon.socket.display());
                if let Some(version) = &app_server_version {
                    detail.push_str(&format!("（app-server {version}）"));
                }
                (
                    DaemonInfo {
                        state: "running".to_string(),
                        detail,
                        socket: Some(daemon.socket.display().to_string()),
                        app_server_version,
                        managed_codex_version,
                    },
                    reported,
                )
            }
            discovery::DaemonState::Absent { evidence } => (
                DaemonInfo {
                    state: "absent".to_string(),
                    detail: evidence,
                    socket: Some(socket),
                    app_server_version: None,
                    managed_codex_version: None,
                },
                None,
            ),
        },
        Err(error) => (
            DaemonInfo {
                state: "error".to_string(),
                detail: error.to_string(),
                socket: Some(socket),
                app_server_version: None,
                managed_codex_version: None,
            },
            None,
        ),
    }
}

fn bridge_detail(port: u16, listening: bool, exposed: Option<bool>) -> String {
    if !listening {
        return format!("127.0.0.1:{port} 未监听");
    }
    match exposed {
        Some(true) => format!("端口 {port} 还监听在非环回地址（不应发生）"),
        Some(false) => format!("127.0.0.1:{port} 仅本机环回监听"),
        None => format!("127.0.0.1:{port} 监听中（本平台无法复核绑定地址）"),
    }
}

fn cola_info(lock: crate::LockState) -> ComponentInfo {
    match lock {
        crate::LockState::Held(pid) => ComponentInfo {
            state: "running".to_string(),
            detail: format!("运行中 (PID {pid})"),
        },
        crate::LockState::Absent => ComponentInfo {
            state: "absent".to_string(),
            detail: "未运行".to_string(),
        },
        crate::LockState::Stale(pid) => ComponentInfo {
            state: "stale".to_string(),
            detail: format!("陈旧的单例锁（PID {pid} 已不存在）"),
        },
        crate::LockState::Foreign(pid) => ComponentInfo {
            state: "foreign".to_string(),
            detail: format!("单例锁指向非 cola 进程 PID {pid}"),
        },
        crate::LockState::Malformed => ComponentInfo {
            state: "malformed".to_string(),
            detail: "单例锁文件损坏或不可读".to_string(),
        },
    }
}

pub(crate) fn desktop_detail(
    host: platform::HostPlatform,
    mode: Mode,
    topology: &DesktopTopology,
    port: u16,
    desktop: &DesktopInstallation,
    profile: InstallationProfile,
) -> String {
    if !host.supports_desktop() {
        return format!(
            "{} 不支持 ChatGPT Desktop；共享 Codex daemon 通过 AF_UNIX 控制套接字直连（无需 Desktop bridge）",
            host.label()
        );
    }
    if !desktop.installed
        && let Some(error) = &desktop.query_error
    {
        return format!("无法确认 ChatGPT Desktop 安装状态：{error}");
    }
    if !profile.uses_desktop() && !desktop.installed {
        return format!(
            "ChatGPT Desktop 未安装（{} 画像，不使用 Desktop）",
            profile.as_str()
        );
    }
    let running = !topology.processes.is_empty();
    let embedded: Vec<String> = topology
        .embedded
        .iter()
        .map(|child| format!("PID {}", child.pid))
        .collect();
    if !desktop.installed {
        return "ChatGPT Desktop 未安装".to_string();
    }
    if !running {
        let detail = match &desktop.package_version {
            Some(version) => format!("ChatGPT Desktop 已安装（版本 {version}），未运行"),
            None => "ChatGPT Desktop 已安装，未运行".to_string(),
        };
        return match mode {
            Mode::Standalone => format!("standalone 模式：{detail}"),
            Mode::Shared => detail,
        };
    }
    let pids = topology
        .processes
        .iter()
        .map(|process| format!("PID {}", process.pid))
        .collect::<Vec<_>>()
        .join(", ");
    let transport = connection_transport(host, port);
    match mode {
        Mode::Shared => {
            if !embedded.is_empty() {
                format!(
                    "ChatGPT Desktop ({pids}) 正在使用内嵌 app-server（{}）",
                    embedded.join(", ")
                )
            } else if topology.attached == Some(true) {
                format!("ChatGPT Desktop ({pids}) 已连接到共享 daemon（{transport}）")
            } else if topology.attached == Some(false) {
                format!("ChatGPT Desktop ({pids}) 正在运行，但未连接到共享 daemon（{transport}）")
            } else {
                format!(
                    "ChatGPT Desktop ({pids}) 正在运行；当前平台无法探测到共享 daemon 的连接（{transport}）"
                )
            }
        }
        Mode::Standalone => {
            if topology.attached == Some(true) {
                format!("standalone 模式：ChatGPT Desktop ({pids}) 仍连接到共享 daemon（{transport}）")
            } else if !embedded.is_empty() {
                format!(
                    "standalone 模式：ChatGPT Desktop ({pids}) 使用内嵌 app-server（{}）",
                    embedded.join(", ")
                )
            } else {
                format!("standalone 模式：ChatGPT Desktop ({pids}) 未连接到共享 daemon")
            }
        }
    }
}

fn connection_transport(host: platform::HostPlatform, port: u16) -> String {
    if host.uses_bridge() {
        format!("bridge 127.0.0.1:{port}")
    } else {
        "共享 Codex daemon".to_string()
    }
}

pub(crate) fn render_status(status: &CompanionStatus) -> String {
    let mut out = String::new();
    out.push_str(&format!("cola companion — {}\n", status.version));
    if !status.platform.supports_desktop() {
        out.push_str(&format!(
            "拓扑: {} 共享 Codex daemon（AF_UNIX 控制套接字直连，无 Desktop bridge；Desktop 传输模式不适用）\n",
            status.platform.label()
        ));
    } else if profile_uses_desktop(status) {
        if status.platform.uses_bridge() {
            let target = if status.mode == Mode::Standalone.as_str() {
                "内嵌 app-server（CODEX_APP_SERVER_WS_URL 未设置）".to_string()
            } else {
                format!("{} → 共享 daemon", status.bridge_url)
            };
            out.push_str(&format!("模式: {} → {}\n", status.mode, target));
            if status.platform == platform::HostPlatform::Macos && status.mode != Mode::Standalone.as_str() {
                out.push_str(
                    "提示: macOS WebSocket bridge 不携带 Desktop 本地 -c overrides；Desktop 自带 Computer Use/Browser 等工具可能降级\n",
                );
            }
        } else {
            out.push_str(&format!("模式: {} → 共享 Codex daemon\n", status.mode));
        }
    } else {
        out.push_str(&format!(
            "模式: {}（{} 画像不使用 Desktop 传输）\n",
            status.mode,
            status.installation.profile.as_str()
        ));
    }
    if let Some(error) = &status.mode_error {
        out.push_str(&format!("状态文件错误: {error}\n"));
    }
    out.push_str(&format!(
        "配置: {}\n",
        match &status.config_path {
            Some(path) if status.config_ok => path.clone(),
            Some(path) => format!("{path}（解析失败）"),
            None => "未找到（~/.cola/cola.toml）".to_string(),
        }
    ));
    out.push_str(&format!(
        "客户端: {}\n",
        match (&status.client.id, &status.client.kind) {
            (Some(id), Some(kind)) => format!("{id} ({kind})"),
            _ => "未知".to_string(),
        }
    ));
    out.push_str(&format!("安装画像: {}\n", status.installation.profile.as_str()));
    out.push_str(&format!("Codex CLI: {}\n", selected_cli_line(status)));
    out.push_str(&format!("Supervisor: {}\n", supervisor_line(status)));
    out.push_str(&format!("环境变量: {}\n", env_line(&status.env)));
    out.push_str(&format!(
        "Codex app-server daemon: {}\n",
        component_line(&status.daemon.state, &status.daemon.detail)
    ));
    out.push_str(&format!(
        "Bridge: {}\n",
        component_line(&status.bridge.state, &status.bridge.detail)
    ));
    out.push_str(&format!(
        "Cola: {}\n",
        component_line(&status.cola.state, &status.cola.detail)
    ));
    out.push_str(&format!("Desktop: {}\n", status.desktop.detail));
    out.push_str(&format!("Desktop bundle: {}\n", desktop_bundle_line(status)));
    out.push_str(&format!("日志: {}\n", status.log_path));
    out
}

fn selected_cli_line(status: &CompanionStatus) -> String {
    installation::selected_cli_label(status.installation.selected_cli.as_ref())
}

fn is_legacy_supervisor(status: &CompanionStatus) -> bool {
    status.supervisor.registered == Some(true)
        && status.supervisor.pid.is_none()
        && status.supervisor.launches_companion == Some(false)
}

fn supervisor_line(status: &CompanionStatus) -> String {
    if is_legacy_supervisor(status) {
        let unit = if status.platform == platform::HostPlatform::Macos {
            "旧 LaunchAgent（直接启动 cola，不先启动共享 daemon 与 supervisor）"
        } else {
            "旧 systemd 用户单元（直接启动 cola，登录时不先启动共享 daemon）"
        };
        return format!("⚠️ 已注册{unit}——运行 `cola autostart enable` 更新");
    }
    match (status.supervisor.pid, status.supervisor.registered) {
        (Some(pid), _) => format!("✅ 运行中 (PID {pid})"),
        (None, Some(true)) => "❌ 已注册但未运行".to_string(),
        (None, Some(false)) => "✗ 未注册".to_string(),
        (None, None) => "? 自启动状态未知".to_string(),
    }
}

fn desktop_bundle_line(status: &CompanionStatus) -> String {
    if !status.platform.supports_desktop() {
        return format!("不适用（{} 不支持 ChatGPT Desktop）", status.platform.label());
    }
    if !status.desktop.installed {
        return match &status.desktop.query_error {
            Some(error) => format!("⚠️ 无法确认 ChatGPT Desktop 安装状态：{error}"),
            None => "未安装".to_string(),
        };
    }
    if let Some(version) = &status.desktop.bundle_version {
        let path = status.desktop.bundle_path.as_deref().unwrap_or("<unknown>");
        let drift = status
            .daemon
            .app_server_version
            .as_deref()
            .filter(|server| *server != version)
            .map(|server| format!("（与 daemon app-server {server} 不一致）"))
            .unwrap_or_default();
        return format!("✅ {path}（{version}）{drift}");
    }
    match &status.desktop.runtime_error {
        Some(error) => format!("❌ {error}"),
        None => "版本未知".to_string(),
    }
}

fn env_line(env: &EnvStatus) -> String {
    let mark = match env.state.as_str() {
        "applied" => "✅",
        "drift" => "❌",
        "unavailable" => "⚠️",
        _ => "ℹ️",
    };
    format!("{mark} {}", env.detail)
}

fn component_line(state: &str, detail: &str) -> String {
    let mark = match state {
        "running" | "listening" => "✅",
        "absent" | "down" => "✗",
        "skipped" => "ℹ️",
        _ => "❌",
    };
    format!("{mark} {detail}")
}

pub(crate) fn render_doctor(checks: &[Check]) -> String {
    crate::status::render_doctor(checks)
}

pub(crate) fn doctor_ok(checks: &[Check]) -> bool {
    crate::status::doctor_ok(checks)
}

pub(crate) fn doctor_json(checks: &[Check]) -> serde_json::Value {
    serde_json::json!({
        "ready": doctor_ok(checks),
        "checks": checks,
    })
}

pub(crate) fn doctor_checks(status: &CompanionStatus) -> Vec<Check> {
    vec![
        config_check(status),
        installation_check(status),
        mode_check(status),
        supervisor_check(status),
        daemon_check(status),
        version_check(status),
        bridge_check(status),
        cola_check(status),
        desktop_check(status),
    ]
}

fn config_check(status: &CompanionStatus) -> Check {
    match (&status.config_path, status.config_ok) {
        (Some(path), true) if status.client.id.is_some() => Check::pass("Companion 配置", path.clone()),
        (Some(_), true) => Check::fail(
            "Companion 配置",
            "Agent 客户端配置无效——运行 `cola config validate`",
        ),
        (Some(path), false) => Check::fail(
            "Companion 配置",
            format!("{path} 无法解析——运行 `cola config validate`"),
        ),
        (None, _) => Check::fail(
            "Companion 配置",
            "未找到配置（~/.cola/cola.toml）——先运行 `cola setup`",
        ),
    }
}

fn installation_check(status: &CompanionStatus) -> Check {
    if !status.client.codex {
        return Check::pass("Codex 安装画像", "当前客户端不是 Codex，跳过安装画像");
    }
    installation::installation_check(&InstallationCheckFacts {
        profile: status.installation.profile,
        desktop_supported: status.platform.supports_desktop(),
        runtime_error: status.desktop.runtime_error.as_deref(),
        query_error: status.desktop.query_error.as_deref(),
        bundle_path: status.desktop.bundle_path.as_deref(),
        bundle_version: status.desktop.bundle_version.as_deref(),
        selected: status.installation.selected_cli.as_ref(),
    })
}

fn mode_check(status: &CompanionStatus) -> Check {
    if let Some(error) = &status.mode_error {
        return Check::fail(
            "Companion 模式",
            format!("{error}；请使用匹配的 cola 版本或删除 `~/.cola/companion.json`"),
        );
    }
    if !status.platform.supports_desktop() {
        return Check::pass(
            "Companion 模式",
            format!(
                "{} 共享 Codex daemon 通过 AF_UNIX 控制套接字直连，Desktop 传输模式不适用",
                status.platform.label()
            ),
        );
    }
    if !status.client.codex {
        return Check::pass("Companion 模式", "当前客户端不是 Codex，跳过 Desktop 传输模式");
    }
    if !profile_uses_desktop(status) {
        return Check::pass(
            "Companion 模式",
            format!(
                "{} 画像不管理 Desktop 传输模式",
                status.installation.profile.as_str()
            ),
        );
    }
    match status.env.state.as_str() {
        "applied" => Check::pass(
            "Companion 模式",
            format!("{}：{}", status.mode, status.env.detail),
        ),
        "unsupported" => Check::warn("Companion 模式", status.env.detail.clone()),
        "unavailable" => Check::fail(
            "Companion 模式",
            format!(
                "{}；运行 `cola companion mode {}` 重新应用",
                status.env.detail, status.mode
            ),
        ),
        _ => Check::fail(
            "Companion 模式",
            format!(
                "{}；运行 `cola companion mode {}` 重新应用",
                status.env.detail, status.mode
            ),
        ),
    }
}

fn profile_uses_desktop(status: &CompanionStatus) -> bool {
    status.installation.profile.uses_desktop()
}

fn supervisor_check(status: &CompanionStatus) -> Check {
    match (status.supervisor.pid, status.supervisor.registered) {
        (Some(pid), _) => Check::pass("Companion Supervisor", format!("运行中 (PID {pid})")),
        (None, Some(true)) if is_legacy_supervisor(status) => {
            let detail = if status.platform == platform::HostPlatform::Macos {
                "已注册的 LaunchAgent 直接启动 cola（旧拓扑），登录时不会先启动共享 Codex daemon/supervisor——运行 `cola autostart enable` 更新 plist，然后重新登录或 `launchctl kickstart -k gui/$(id -u)/com.cola.bot`".to_string()
            } else {
                "已注册的 systemd 用户单元直接启动 cola（旧拓扑），登录时不会先启动共享 Codex daemon——运行 `cola autostart enable` 更新单元，然后重新登录或 `systemctl --user restart cola.service`".to_string()
            };
            if status.client.codex {
                Check::fail("Companion Supervisor", detail)
            } else {
                Check::warn("Companion Supervisor", detail)
            }
        }
        (None, Some(true)) => Check::fail(
            "Companion Supervisor",
            "已注册自启动，但 supervisor 未运行——运行 `cola autostart enable` 或重新登录",
        ),
        (None, Some(false)) => Check::warn(
            "Companion Supervisor",
            "未注册自启动——运行 `cola autostart enable`",
        ),
        (None, None) => Check::warn(
            "Companion Supervisor",
            "无法读取自启动注册（查询超时）——检查 `cola autostart status`",
        ),
    }
}

fn daemon_check(status: &CompanionStatus) -> Check {
    if !status.client.codex {
        return Check::pass(
            "Codex app-server daemon",
            "当前客户端不是 Codex，跳过 daemon 生命周期",
        );
    }
    let remedy = daemon_remedy(status);
    match status.daemon.state.as_str() {
        "running" => Check::pass("Codex app-server daemon", status.daemon.detail.clone()),
        "absent" => Check::fail(
            "Codex app-server daemon",
            format!("未运行：{}；{remedy}", status.daemon.detail),
        ),
        _ => Check::fail(
            "Codex app-server daemon",
            format!("{}；{remedy}", status.daemon.detail),
        ),
    }
}

fn daemon_remedy(status: &CompanionStatus) -> String {
    match status.installation.profile {
        InstallationProfile::DesktopOnly => match &status.desktop.runtime_error {
            Some(error) => format!(
                "{error}；修复 ChatGPT Desktop 内置 runtime，或安装独立 Codex CLI 到 PATH"
            ),
            None => {
                "把 `start_server` 设为 auto 后运行 `cola companion repair`（使用 ChatGPT Desktop 内置 Codex runtime）；若上游 runtime 报 `no complete local package`，说明该 Desktop bundle 缺少完整 package 布局，需要安装独立 Codex CLI 到 PATH"
                    .to_string()
            }
        },
        InstallationProfile::Both => {
            "运行 `cola companion repair`（或 `codex app-server daemon start`）".to_string()
        }
        InstallationProfile::None => "安装 Codex CLI 并加入 PATH，或安装 ChatGPT Desktop".to_string(),
        InstallationProfile::CliOnly => {
            "运行 `codex app-server daemon start`（或把 `start_server` 设为 auto 后运行 `cola companion repair`）".to_string()
        }
        InstallationProfile::Unknown => {
            "无法确认 ChatGPT Desktop 安装状态——检查 Appx 包/权限后运行 `cola companion repair`".to_string()
        }
    }
}

fn version_check(status: &CompanionStatus) -> Check {
    if !status.client.codex {
        return Check::pass("Codex 版本", "当前客户端不是 Codex，跳过版本核对");
    }
    if status.daemon.state != "running" {
        return Check::warn(
            "Codex 版本",
            "daemon 未运行，无法核对 app-server、选中 CLI 与 Desktop bundle 版本",
        );
    }
    let server = status.daemon.app_server_version.as_deref();
    let managed = status.daemon.managed_codex_version.as_deref();
    let mut summary = Vec::new();
    let mut issues = Vec::new();
    match (server, managed) {
        (Some(server), Some(managed)) => {
            summary.push(format!("daemon app-server {server}"));
            summary.push(format!("managed binary {managed}"));
            if server != managed {
                issues.push(format!(
                    "daemon 报告 app-server {server}，managed binary 为 {managed}"
                ));
            }
        }
        (Some(server), None) => {
            summary.push(format!("daemon app-server {server}"));
            issues.push("daemon 版本报告缺少 managedCodexVersion，无法核对协议兼容性".to_string());
        }
        (None, Some(managed)) => {
            summary.push(format!("managed binary {managed}"));
            issues.push("daemon 版本报告缺少 appServerVersion，无法核对协议兼容性".to_string());
        }
        (None, None) => issues.push(
            "daemon 版本报告缺少 appServerVersion 或 managedCodexVersion，无法核对协议兼容性".to_string(),
        ),
    }
    if let Some(selected) = &status.installation.selected_cli {
        let version = selected.version.as_deref().unwrap_or("版本未知");
        summary.push(format!(
            "选中 CLI {}（{}）{version}",
            selected.source, selected.path
        ));
    }
    if status.desktop.installed {
        match &status.desktop.bundle_version {
            Some(bundle) => {
                summary.push(format!("Desktop bundle {bundle}"));
                if let Some(server) = server
                    && bundle != server
                {
                    issues.push(format!(
                        "Desktop bundle 版本 {bundle} 与 daemon app-server {server} 不一致"
                    ));
                }
            }
            None => {
                issues.push(
                    status
                        .desktop
                        .runtime_error
                        .clone()
                        .unwrap_or_else(|| "无法读取 Desktop bundle 版本".to_string()),
                );
            }
        }
    }
    if issues.is_empty() {
        Check::pass("Codex 版本", format!("{} 一致", summary.join("；")))
    } else {
        let detail = if summary.is_empty() {
            issues.join("；")
        } else {
            format!("{}；{}", issues.join("；"), summary.join("；"))
        };
        Check::warn("Codex 版本", format!("{detail}——重启/更新 Codex 使版本一致"))
    }
}

fn bridge_check(status: &CompanionStatus) -> Check {
    if !status.client.codex {
        return Check::pass("Companion bridge", "当前客户端不是 Codex，跳过 bridge 生命周期");
    }
    if !status.platform.supports_desktop() {
        return Check::pass(
            "Companion bridge",
            format!(
                "{} 共享 Codex daemon 拓扑不需要 Desktop bridge（直连 AF_UNIX 控制套接字）",
                status.platform.label()
            ),
        );
    }
    if !status.platform.uses_bridge() {
        return Check::pass(
            "Companion bridge",
            format!(
                "{} 直接通过 AF_UNIX 控制套接字连接共享 daemon，不需要 Desktop bridge",
                status.platform.label()
            ),
        );
    }
    if !profile_uses_desktop(status) {
        return Check::pass(
            "Companion bridge",
            format!(
                "{} 画像不使用 Desktop bridge",
                status.installation.profile.as_str()
            ),
        );
    }
    match status.bridge.state.as_str() {
        "listening" => Check::pass("Companion bridge", status.bridge.detail.clone()),
        "exposed" => Check::fail(
            "Companion bridge",
            format!(
                "{}；bridge 只能监听 127.0.0.1——停止该监听并重启 companion",
                status.bridge.detail
            ),
        ),
        "foreign" => Check::fail(
            "Companion bridge",
            format!(
                "{}；停止占用端口的进程后运行 `cola companion repair`",
                status.bridge.detail
            ),
        ),
        _ => Check::fail(
            "Companion bridge",
            format!(
                "{}；运行 `cola companion repair` 启动 bridge",
                status.bridge.detail
            ),
        ),
    }
}

fn cola_check(status: &CompanionStatus) -> Check {
    if status.cola.state == "running" {
        Check::pass("Cola", status.cola.detail.clone())
    } else {
        Check::fail(
            "Cola",
            format!(
                "{}；运行 `cola companion repair` 或 `cola autostart enable`",
                status.cola.detail
            ),
        )
    }
}

fn desktop_check(status: &CompanionStatus) -> Check {
    if !status.client.codex {
        return Check::pass("ChatGPT Desktop", "当前客户端不是 Codex，跳过 Desktop 拓扑");
    }
    if !status.platform.supports_desktop() {
        return Check::pass(
            "ChatGPT Desktop",
            format!(
                "{} 不支持 ChatGPT Desktop；共享 Codex daemon 通过 AF_UNIX 控制套接字直连（无需 Desktop 拓扑）",
                status.platform.label()
            ),
        );
    }
    if let Some(error) = &status.desktop.query_error {
        return Check::warn(
            "ChatGPT Desktop",
            format!(
                "无法确认 ChatGPT Desktop 安装状态：{error}；检查 Appx 包/权限后重试（supervisor 保持现有 Desktop 传输不变）"
            ),
        );
    }
    if !profile_uses_desktop(status) {
        return Check::pass(
            "ChatGPT Desktop",
            format!(
                "{}（{} 画像不需要 Desktop 拓扑）",
                status.desktop.detail,
                status.installation.profile.as_str()
            ),
        );
    }
    let standalone = status.mode == Mode::Standalone.as_str();
    let shared_link = if status.platform.uses_bridge() {
        format!("共享 bridge {}", status.bridge_url)
    } else {
        "共享 Codex daemon".to_string()
    };
    if standalone {
        if status.desktop.attached == Some(true) {
            return Check::warn(
                "ChatGPT Desktop",
                "standalone 模式但 Desktop 仍连接到共享 daemon/bridge——完全退出 Desktop 后运行 `cola companion desktop --standalone`",
            );
        }
        return Check::pass("ChatGPT Desktop", status.desktop.detail.clone());
    }
    if !status.desktop.embedded.is_empty() {
        let pids = status
            .desktop
            .embedded
            .iter()
            .map(|child| format!("PID {}", child.pid))
            .collect::<Vec<_>>()
            .join("、");
        return Check::fail(
            "ChatGPT Desktop",
            format!(
                "Desktop 正在使用内嵌 app-server（{pids}），它与共享 daemon 不共享线程；完全退出 ChatGPT Desktop 后运行 `cola companion desktop`"
            ),
        );
    }
    if status.desktop.processes.is_empty() {
        return Check::pass(
            "ChatGPT Desktop",
            format!(
                "{}；打开后通过 {} 连接共享 daemon（共享模式）",
                status.desktop.detail, shared_link
            ),
        );
    }
    if status.desktop.attached == Some(true) {
        return Check::pass("ChatGPT Desktop", status.desktop.detail.clone());
    }
    if status.desktop.attached == Some(false) {
        let detail = if status.platform.uses_bridge() {
            "Desktop 正在运行但未连接共享 bridge；完全退出后运行 `cola companion desktop` 或重新打开"
                .to_string()
        } else {
            "Desktop 正在运行但未连接共享 daemon（可能仍在用内嵌 server，或 launchctl 环境变量未到达 GUI）；完全退出后运行 `cola companion desktop` 重新启动".to_string()
        };
        return Check::fail("ChatGPT Desktop", detail);
    }
    Check::warn("ChatGPT Desktop", status.desktop.detail.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::companion::platform::{DesktopProcess, EmbeddedChild};
    use crate::status::CheckStatus;

    fn sample_status() -> CompanionStatus {
        CompanionStatus {
            version: "cola 0.17.1".to_string(),
            platform: platform::HostPlatform::Windows,
            mode: "shared".to_string(),
            mode_error: None,
            bridge_url: "ws://127.0.0.1:4500".to_string(),
            log_path: "/home/u/.cola/companion.log".to_string(),
            config_path: Some("/home/u/.cola/cola.toml".to_string()),
            config_ok: true,
            client: ClientInfo {
                id: Some("codex".to_string()),
                kind: Some("codex".to_string()),
                codex: true,
            },
            env: EnvStatus {
                key: Some("CODEX_APP_SERVER_WS_URL".to_string()),
                expected: Some("ws://127.0.0.1:4500".to_string()),
                actual: Some("ws://127.0.0.1:4500".to_string()),
                applied: Some(true),
                state: "applied".to_string(),
                detail: "CODEX_APP_SERVER_WS_URL=ws://127.0.0.1:4500".to_string(),
            },
            supervisor: SupervisorInfo {
                registered: Some(true),
                binary: Some("/apps/cola-companion.exe".to_string()),
                launches_companion: None,
                pid: Some(42),
            },
            daemon: DaemonInfo {
                state: "running".to_string(),
                detail: "运行中（app-server 0.179.0）".to_string(),
                socket: Some("/home/u/.codex/app-server-control/app-server-control.sock".to_string()),
                app_server_version: Some("0.179.0".to_string()),
                managed_codex_version: Some("0.179.0".to_string()),
            },
            bridge: ComponentInfo {
                state: "listening".to_string(),
                detail: "127.0.0.1:4500 仅本机环回监听".to_string(),
            },
            cola: ComponentInfo {
                state: "running".to_string(),
                detail: "运行中 (PID 43)".to_string(),
            },
            desktop: DesktopInfo {
                installed: true,
                package_version: Some("26.1215.22330.0".to_string()),
                bundle_path: Some(r"C:\Apps\OpenAI.Codex\app\resources\codex.exe".to_string()),
                bundle_version: Some("0.179.0".to_string()),
                runtime_error: None,
                query_error: None,
                processes: Vec::new(),
                embedded: Vec::new(),
                connections: Some(Vec::new()),
                attached: None,
                detail: "ChatGPT Desktop 已安装（版本 26.1215.22330.0），未运行".to_string(),
            },
            installation: InstallationInfo {
                profile: InstallationProfile::Both,
                cli_installed: true,
                selected_cli: Some(SelectedCliReport {
                    source: "daemon-managed".to_string(),
                    path: "/home/u/.codex/packages/app-server-daemon/current/bin/codex".to_string(),
                    version: Some("0.179.0".to_string()),
                }),
            },
        }
    }

    fn check<'a>(checks: &'a [Check], label: &str) -> &'a Check {
        checks
            .iter()
            .find(|check| check.label == label)
            .unwrap_or_else(|| panic!("missing check {label}"))
    }

    #[test]
    fn a_healthy_shared_topology_passes_every_check() {
        let checks = doctor_checks(&sample_status());
        assert!(
            checks.iter().all(|check| check.status == CheckStatus::Pass),
            "{checks:?}"
        );
    }

    #[test]
    fn a_drifted_shared_env_is_a_failure_with_the_mode_remedy() {
        let mut status = sample_status();
        status.env.state = "drift".to_string();
        status.env.applied = Some(false);
        status.env.detail = "期望 CODEX_APP_SERVER_WS_URL=ws://127.0.0.1:4500，但用户环境未设置".to_string();
        let checks = doctor_checks(&status);
        let mode = check(&checks, "Companion 模式");
        assert_eq!(mode.status, CheckStatus::Fail);
        assert!(
            mode.detail.contains("cola companion mode shared"),
            "{}",
            mode.detail
        );
    }

    #[test]
    fn desktop_with_an_embedded_server_fails_with_the_relaunch_remedy() {
        let mut status = sample_status();
        status.desktop.processes = vec![DesktopProcess {
            pid: 10,
            name: "ChatGPT.exe".to_string(),
            exe: Some(r"C:\Apps\ChatGPT.exe".to_string()),
        }];
        status.desktop.embedded = vec![EmbeddedChild {
            pid: 11,
            parent: 10,
            cmd: "codex.exe app-server".to_string(),
        }];
        status.desktop.attached = Some(false);
        let checks = doctor_checks(&status);
        let desktop = check(&checks, "ChatGPT Desktop");
        assert_eq!(desktop.status, CheckStatus::Fail);
        assert!(
            desktop.detail.contains("cola companion desktop"),
            "{}",
            desktop.detail
        );
    }

    fn standalone_status() -> CompanionStatus {
        let mut status = sample_status();
        status.mode = "standalone".to_string();
        status.env.expected = None;
        status.env.actual = None;
        status.env.detail = "CODEX_APP_SERVER_WS_URL 未设置（standalone 模式）".to_string();
        status.desktop.processes = vec![DesktopProcess {
            pid: 10,
            name: "ChatGPT.exe".to_string(),
            exe: Some(r"C:\Apps\ChatGPT.exe".to_string()),
        }];
        status
    }

    #[test]
    fn standalone_mode_passes_with_an_embedded_desktop() {
        let mut status = standalone_status();
        status.desktop.embedded = vec![EmbeddedChild {
            pid: 11,
            parent: 10,
            cmd: "codex.exe app-server".to_string(),
        }];
        status.desktop.attached = Some(false);
        status.desktop.detail =
            "standalone 模式：ChatGPT Desktop (PID 10) 使用内嵌 app-server（PID 11）".to_string();
        let checks = doctor_checks(&status);
        let desktop = check(&checks, "ChatGPT Desktop");
        assert_eq!(desktop.status, CheckStatus::Pass);
        assert_eq!(
            desktop.detail.matches("standalone 模式：").count(),
            1,
            "the standalone prefix must appear once: {}",
            desktop.detail
        );
    }

    #[test]
    fn standalone_doctor_names_the_mode_when_desktop_is_not_running() {
        let mut status = standalone_status();
        status.desktop.processes.clear();
        status.desktop.attached = None;
        status.desktop.detail = desktop_detail(
            platform::HostPlatform::Windows,
            Mode::Standalone,
            &DesktopTopology {
                processes: Vec::new(),
                embedded: Vec::new(),
                connections: Some(Vec::new()),
                attached: None,
            },
            4500,
            &DesktopInstallation {
                installed: true,
                package_version: Some("26.1215.22330.0".to_string()),
                ..DesktopInstallation::default()
            },
            InstallationProfile::Both,
        );
        let checks = doctor_checks(&status);
        let desktop = check(&checks, "ChatGPT Desktop");
        assert_eq!(desktop.status, CheckStatus::Pass);
        assert_eq!(
            desktop.detail.matches("standalone 模式：").count(),
            1,
            "{}",
            desktop.detail
        );
    }

    #[test]
    fn standalone_mode_warns_when_desktop_stays_attached() {
        let mut status = standalone_status();
        status.desktop.attached = Some(true);
        let checks = doctor_checks(&status);
        assert_eq!(check(&checks, "ChatGPT Desktop").status, CheckStatus::Warn);
    }

    #[test]
    fn a_newer_companion_state_fails_the_mode_check() {
        let mut status = sample_status();
        status.mode = "unsupported".to_string();
        status.mode_error = Some("companion.json 的格式版本 99 高于当前支持的版本 1".to_string());
        let checks = doctor_checks(&status);
        let mode = check(&checks, "Companion 模式");
        assert_eq!(mode.status, CheckStatus::Fail);
        assert!(mode.detail.contains("版本 99"), "{}", mode.detail);
    }

    #[test]
    fn a_foreign_listener_on_the_bridge_port_fails_with_a_stop_remedy() {
        let mut status = sample_status();
        status.bridge.state = "foreign".to_string();
        status.bridge.detail = "端口 4500 已被其他进程占用（PID 77），不是 companion bridge".to_string();
        let checks = doctor_checks(&status);
        let bridge = check(&checks, "Companion bridge");
        assert_eq!(bridge.status, CheckStatus::Fail);
        assert!(bridge.detail.contains("PID 77"), "{}", bridge.detail);
    }

    #[test]
    fn bridge_on_a_non_loopback_address_is_a_failure() {
        let mut status = sample_status();
        status.bridge.state = "exposed".to_string();
        status.bridge.detail = "端口 4500 还监听在非环回地址（不应发生）".to_string();
        let checks = doctor_checks(&status);
        assert_eq!(check(&checks, "Companion bridge").status, CheckStatus::Fail);
    }

    #[test]
    fn an_unresolvable_active_client_fails_the_config_check() {
        let mut status = sample_status();
        status.config_ok = true;
        status.client = ClientInfo {
            id: None,
            kind: None,
            codex: false,
        };
        let checks = doctor_checks(&status);
        assert_eq!(check(&checks, "Companion 配置").status, CheckStatus::Fail);
    }

    #[test]
    fn env_status_reports_drift_for_a_mismatched_shared_value() {
        let action = EnvAction::Set {
            name: "CODEX_APP_SERVER_WS_URL",
            value: "ws://127.0.0.1:4500".to_string(),
        };
        let status = env_status(
            Mode::Shared,
            &action,
            EnvObservation::Value("ws://127.0.0.1:9999".to_string()),
        );
        assert_eq!(status.state, "drift");
        assert_eq!(status.applied, Some(false));
        assert!(status.detail.contains("127.0.0.1:9999"));
    }

    #[test]
    fn opencode_client_skips_codex_only_rows() {
        let mut status = sample_status();
        status.client = ClientInfo {
            id: Some("default".to_string()),
            kind: Some("opencode".to_string()),
            codex: false,
        };
        status.daemon.state = "absent".to_string();
        status.bridge.state = "down".to_string();
        status.env.state = "drift".to_string();
        status.env.applied = Some(false);
        let checks = doctor_checks(&status);
        assert_eq!(check(&checks, "Companion 模式").status, CheckStatus::Pass);
        assert_eq!(
            check(&checks, "Codex app-server daemon").status,
            CheckStatus::Pass
        );
        assert_eq!(check(&checks, "Companion bridge").status, CheckStatus::Pass);
        assert_eq!(check(&checks, "ChatGPT Desktop").status, CheckStatus::Pass);
    }
    fn cli_only_status() -> CompanionStatus {
        let mut status = sample_status();
        status.installation = InstallationInfo {
            profile: InstallationProfile::CliOnly,
            cli_installed: true,
            selected_cli: Some(SelectedCliReport {
                source: "cli".to_string(),
                path: "/usr/bin/codex".to_string(),
                version: Some("0.179.0".to_string()),
            }),
        };
        status.desktop.installed = false;
        status.desktop.package_version = None;
        status.desktop.bundle_path = None;
        status.desktop.bundle_version = None;
        status.desktop.detail = "ChatGPT Desktop 未安装（cli-only 画像，不使用 Desktop）".to_string();
        status.bridge = ComponentInfo {
            state: "skipped".to_string(),
            detail: "cli-only 画像不使用 Desktop bridge".to_string(),
        };
        status.env = EnvStatus {
            key: None,
            expected: None,
            actual: None,
            applied: None,
            state: "skipped".to_string(),
            detail: "cli-only 画像不管理 Desktop 传输环境变量".to_string(),
        };
        status
    }

    fn linux_status() -> CompanionStatus {
        let mut status = sample_status();
        status.platform = platform::HostPlatform::Linux;
        status.mode = "not-applicable".to_string();
        status.bridge_url = String::new();
        status.env = EnvStatus {
            key: None,
            expected: None,
            actual: None,
            applied: None,
            state: "skipped".to_string(),
            detail: "Linux 共享 Codex daemon 直接使用 AF_UNIX 控制套接字，不管理 Desktop 传输环境变量"
                .to_string(),
        };
        status.supervisor = SupervisorInfo {
            registered: Some(true),
            binary: Some("/usr/bin/cola".to_string()),
            launches_companion: Some(true),
            pid: Some(88),
        };
        status.bridge = ComponentInfo {
            state: "skipped".to_string(),
            detail: "Linux 共享 Codex daemon 拓扑不需要 Desktop bridge（直连 AF_UNIX 控制套接字）"
                .to_string(),
        };
        status.desktop = DesktopInfo {
            installed: false,
            package_version: None,
            bundle_path: None,
            bundle_version: None,
            runtime_error: None,
            query_error: None,
            processes: Vec::new(),
            embedded: Vec::new(),
            connections: None,
            attached: None,
            detail: "Linux 不支持 ChatGPT Desktop；共享 Codex daemon 通过 AF_UNIX 控制套接字直连（无需 Desktop bridge）"
                .to_string(),
        };
        status.installation = InstallationInfo {
            profile: InstallationProfile::CliOnly,
            cli_installed: true,
            selected_cli: Some(SelectedCliReport {
                source: "cli".to_string(),
                path: "/usr/bin/codex".to_string(),
                version: Some("0.179.0".to_string()),
            }),
        };
        status
    }

    fn desktop_only_status() -> CompanionStatus {
        let mut status = sample_status();
        status.installation = InstallationInfo {
            profile: InstallationProfile::DesktopOnly,
            cli_installed: false,
            selected_cli: Some(SelectedCliReport {
                source: "desktop-bundle".to_string(),
                path: r"C:\Apps\OpenAI.Codex\app\resources\codex.exe".to_string(),
                version: Some("0.179.0".to_string()),
            }),
        };
        status
    }

    #[test]
    fn cli_only_profile_passes_without_desktop_bridge_or_env() {
        let status = cli_only_status();
        let checks = doctor_checks(&status);
        assert!(
            checks.iter().all(|check| check.status == CheckStatus::Pass),
            "{checks:?}"
        );
        let installation = check(&checks, "Codex 安装画像");
        assert!(
            installation.detail.contains("CLI-only"),
            "{}",
            installation.detail
        );
        assert!(
            installation.detail.contains("/usr/bin/codex"),
            "{}",
            installation.detail
        );
        let text = render_status(&status);
        assert!(text.contains("安装画像: cli-only"), "{text}");
        assert!(
            text.contains("Codex CLI: ✅ cli — /usr/bin/codex（0.179.0）"),
            "{text}"
        );
        assert!(text.contains("Desktop bundle: 未安装"), "{text}");
    }

    #[test]
    fn linux_profile_reports_direct_shared_daemon_without_desktop_claims() {
        let status = linux_status();
        let checks = doctor_checks(&status);
        assert!(
            checks.iter().all(|check| check.status == CheckStatus::Pass),
            "{checks:?}"
        );
        let mode = check(&checks, "Companion 模式");
        assert!(mode.detail.contains("AF_UNIX"), "{}", mode.detail);
        let bridge = check(&checks, "Companion bridge");
        assert!(
            bridge.detail.contains("不需要 Desktop bridge"),
            "{}",
            bridge.detail
        );
        let desktop = check(&checks, "ChatGPT Desktop");
        assert!(
            desktop.detail.contains("不支持 ChatGPT Desktop"),
            "{}",
            desktop.detail
        );
        let installation = check(&checks, "Codex 安装画像");
        assert!(
            installation.detail.contains("当前平台不支持 ChatGPT Desktop"),
            "{}",
            installation.detail
        );
        let text = render_status(&status);
        assert!(text.contains("拓扑: Linux 共享 Codex daemon"), "{text}");
        assert!(!text.contains("ws://127.0.0.1:4500"), "{text}");
        assert!(!text.contains("模式: shared"), "{text}");
        assert!(text.contains("Desktop bundle: 不适用"), "{text}");
        assert!(text.contains("Desktop: Linux 不支持 ChatGPT Desktop"), "{text}");
    }

    #[test]
    fn a_legacy_linux_systemd_unit_fails_doctor_with_the_migration_remedy() {
        let mut status = linux_status();
        status.supervisor = SupervisorInfo {
            registered: Some(true),
            binary: Some("/usr/bin/cola".to_string()),
            launches_companion: Some(false),
            pid: None,
        };
        let checks = doctor_checks(&status);
        let supervisor = check(&checks, "Companion Supervisor");
        assert_eq!(supervisor.status, CheckStatus::Fail);
        assert!(
            supervisor.detail.contains("cola autostart enable"),
            "{}",
            supervisor.detail
        );
        assert!(supervisor.detail.contains("旧拓扑"), "{}", supervisor.detail);
        let text = render_status(&status);
        assert!(text.contains("旧 systemd 用户单元"), "{text}");
    }

    #[test]
    fn a_legacy_linux_unit_is_only_a_warning_for_a_non_codex_client() {
        let mut status = linux_status();
        status.client = ClientInfo {
            id: Some("default".to_string()),
            kind: Some("opencode".to_string()),
            codex: false,
        };
        status.supervisor = SupervisorInfo {
            registered: Some(true),
            binary: Some("/usr/bin/cola".to_string()),
            launches_companion: Some(false),
            pid: None,
        };
        let checks = doctor_checks(&status);
        let supervisor = check(&checks, "Companion Supervisor");
        assert_eq!(supervisor.status, CheckStatus::Warn);
        assert!(
            supervisor.detail.contains("cola autostart enable"),
            "{}",
            supervisor.detail
        );
    }

    #[test]
    fn desktop_only_profile_uses_the_bundled_runtime() {
        let status = desktop_only_status();
        let checks = doctor_checks(&status);
        assert!(
            checks.iter().all(|check| check.status == CheckStatus::Pass),
            "{checks:?}"
        );
        let installation = check(&checks, "Codex 安装画像");
        assert!(
            installation.detail.contains("Desktop-only"),
            "{}",
            installation.detail
        );
        assert!(
            installation.detail.contains("内置 Codex runtime"),
            "{}",
            installation.detail
        );
        let text = render_status(&status);
        assert!(text.contains("安装画像: desktop-only"), "{text}");
        assert!(text.contains("desktop-bundle"), "{text}");
        assert!(text.contains("app-server 0.179.0"), "{text}");
        assert!(text.contains("Desktop bundle: ✅"), "{text}");

        let mut managed = status;
        managed.installation.selected_cli = Some(SelectedCliReport {
            source: "daemon-managed".to_string(),
            path: r"C:\Apps\OpenAI.Codex\app\resources\codex.exe".to_string(),
            version: Some("0.179.0".to_string()),
        });
        let checks = doctor_checks(&managed);
        assert_eq!(
            check(&checks, "Codex 安装画像").status,
            CheckStatus::Pass,
            "a Desktop-only daemon-managed runtime is still the bundled Desktop path"
        );
    }

    #[test]
    fn desktop_only_missing_bundle_fails_with_the_exact_runtime_path() {
        let mut status = desktop_only_status();
        let missing = r"C:\Apps\OpenAI.Codex\app\resources\codex.exe";
        status.desktop.bundle_version = None;
        status.desktop.runtime_error =
            Some(format!("Desktop bundled Codex runtime is missing at `{missing}`"));
        status.installation.selected_cli = None;
        status.daemon = DaemonInfo {
            state: "absent".to_string(),
            detail: "no control socket".to_string(),
            socket: Some("/home/u/.codex/app-server-control/app-server-control.sock".to_string()),
            app_server_version: None,
            managed_codex_version: None,
        };
        let checks = doctor_checks(&status);
        let installation = check(&checks, "Codex 安装画像");
        assert_eq!(installation.status, CheckStatus::Fail);
        assert!(installation.detail.contains(missing), "{}", installation.detail);
        assert!(
            installation.detail.contains("内置 Codex runtime"),
            "{}",
            installation.detail
        );
        let daemon = check(&checks, "Codex app-server daemon");
        assert_eq!(daemon.status, CheckStatus::Fail);
        assert!(daemon.detail.contains(missing), "{}", daemon.detail);
        let text = render_status(&status);
        assert!(text.contains(missing), "{text}");
    }

    #[test]
    fn both_installed_reports_selected_cli_and_desktop_bundle_drift() {
        let mut status = sample_status();
        status.desktop.bundle_version = Some("0.178.0".to_string());
        let checks = doctor_checks(&status);
        let version = check(&checks, "Codex 版本");
        assert_eq!(version.status, CheckStatus::Warn);
        assert!(
            version.detail.contains("Desktop bundle 版本 0.178.0"),
            "{}",
            version.detail
        );
        assert!(
            version.detail.contains("daemon app-server 0.179.0"),
            "{}",
            version.detail
        );
        assert!(
            version.detail.contains("daemon-managed")
                && version.detail.contains("app-server-daemon/current/bin/codex"),
            "{}",
            version.detail
        );
        assert_eq!(check(&checks, "Codex 安装画像").status, CheckStatus::Pass);
        let text = render_status(&status);
        assert!(text.contains("Desktop bundle: ✅"), "{text}");
        assert!(
            text.contains("与 daemon app-server 0.179.0 不一致"),
            "the status surfaces the mismatch: {text}"
        );
    }

    #[test]
    fn desktop_query_failure_is_unknown_not_none_or_skipped() {
        let mut status = sample_status();
        status.installation = InstallationInfo {
            profile: InstallationProfile::Unknown,
            cli_installed: false,
            selected_cli: None,
        };
        status.desktop.installed = false;
        status.desktop.package_version = None;
        status.desktop.bundle_path = None;
        status.desktop.bundle_version = None;
        status.desktop.query_error = Some("Get-AppxPackage timed out".to_string());
        status.desktop.detail = "无法确认 ChatGPT Desktop 安装状态：Get-AppxPackage timed out".to_string();
        status.bridge.state = "down".to_string();
        status.env.state = "drift".to_string();
        status.env.applied = Some(false);

        let checks = doctor_checks(&status);
        let installation = check(&checks, "Codex 安装画像");
        assert_eq!(installation.status, CheckStatus::Fail);
        assert!(
            installation.detail.contains("无法确认 ChatGPT Desktop"),
            "{}",
            installation.detail
        );
        let desktop = check(&checks, "ChatGPT Desktop");
        assert_ne!(desktop.status, CheckStatus::Pass);
        assert!(desktop.detail.contains("无法确认"), "{}", desktop.detail);
        assert_ne!(
            check(&checks, "Companion bridge").status,
            CheckStatus::Pass,
            "a failed Desktop query must not skip the bridge check"
        );
        let text = render_status(&status);
        assert!(text.contains("安装画像: unknown"), "{text}");
        assert!(text.contains("无法确认 ChatGPT Desktop 安装状态"), "{text}");
    }

    #[test]
    fn desktop_only_absent_daemon_names_the_upstream_package_limitation() {
        let mut status = desktop_only_status();
        status.daemon = DaemonInfo {
            state: "absent".to_string(),
            detail: "no control socket".to_string(),
            socket: None,
            app_server_version: None,
            managed_codex_version: None,
        };
        let checks = doctor_checks(&status);
        let daemon = check(&checks, "Codex app-server daemon");
        assert_eq!(daemon.status, CheckStatus::Fail);
        assert!(
            daemon.detail.contains("no complete local package"),
            "{}",
            daemon.detail
        );
    }

    #[test]
    fn neither_installed_fails_with_both_remedies() {
        let mut status = sample_status();
        status.installation = InstallationInfo {
            profile: InstallationProfile::None,
            cli_installed: false,
            selected_cli: None,
        };
        status.desktop.installed = false;
        status.desktop.package_version = None;
        status.desktop.bundle_path = None;
        status.desktop.bundle_version = None;
        status.desktop.detail = "ChatGPT Desktop 未安装（none 画像，不使用 Desktop）".to_string();
        status.bridge.state = "skipped".to_string();
        status.bridge.detail = "none 画像不使用 Desktop bridge".to_string();
        let checks = doctor_checks(&status);
        let installation = check(&checks, "Codex 安装画像");
        assert_eq!(installation.status, CheckStatus::Fail);
        assert!(
            installation.detail.contains("Codex CLI") && installation.detail.contains("ChatGPT Desktop"),
            "{}",
            installation.detail
        );
        assert_eq!(check(&checks, "Companion bridge").status, CheckStatus::Pass);
        assert_eq!(check(&checks, "ChatGPT Desktop").status, CheckStatus::Pass);
        let text = render_status(&status);
        assert!(text.contains("未找到可执行的 Codex CLI"), "{text}");
    }

    fn macos_status() -> CompanionStatus {
        let mut status = sample_status();
        status.platform = platform::HostPlatform::Macos;
        status.bridge_url = "ws://127.0.0.1:4500".to_string();
        status.env = EnvStatus {
            key: Some("CODEX_APP_SERVER_WS_URL".to_string()),
            expected: Some("ws://127.0.0.1:4500".to_string()),
            actual: Some("ws://127.0.0.1:4500".to_string()),
            applied: Some(true),
            state: "applied".to_string(),
            detail: "CODEX_APP_SERVER_WS_URL=ws://127.0.0.1:4500".to_string(),
        };
        status.supervisor = SupervisorInfo {
            registered: Some(true),
            binary: Some("/Users/u/.local/bin/cola".to_string()),
            launches_companion: Some(true),
            pid: Some(42),
        };
        status.bridge = ComponentInfo {
            state: "listening".to_string(),
            detail: "127.0.0.1:4500 监听中（本平台无法复核绑定地址）".to_string(),
        };
        status.desktop = DesktopInfo {
            installed: true,
            package_version: None,
            bundle_path: Some(
                "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex"
                    .to_string(),
            ),
            bundle_version: Some("0.179.0".to_string()),
            runtime_error: None,
            query_error: None,
            processes: vec![DesktopProcess {
                pid: 10,
                name: "ChatGPT".to_string(),
                exe: Some("/Applications/ChatGPT.app/Contents/MacOS/ChatGPT".to_string()),
            }],
            embedded: Vec::new(),
            connections: Some(vec![10]),
            attached: Some(true),
            detail: "ChatGPT Desktop (PID 10) 已连接到共享 daemon（bridge 127.0.0.1:4500）".to_string(),
        };
        status
    }

    #[test]
    fn macos_shared_status_passes_with_bridge_and_companion_launch_agent() {
        let status = macos_status();
        let checks = doctor_checks(&status);
        assert!(
            checks.iter().all(|check| check.status == CheckStatus::Pass),
            "{checks:?}"
        );
        let bridge = check(&checks, "Companion bridge");
        assert_eq!(bridge.status, CheckStatus::Pass);
        assert!(bridge.detail.contains("127.0.0.1:4500"), "{}", bridge.detail);
        let text = render_status(&status);
        assert!(
            text.contains("模式: shared → ws://127.0.0.1:4500 → 共享 daemon"),
            "{text}"
        );
        assert!(
            text.contains("Desktop 自带 Computer Use/Browser 等工具可能降级"),
            "{text}"
        );
    }

    #[test]
    fn macos_running_desktop_that_is_not_attached_fails_doctor() {
        let mut status = macos_status();
        status.desktop.attached = Some(false);
        status.desktop.connections = Some(Vec::new());
        status.desktop.detail =
            "ChatGPT Desktop (PID 10) 正在运行，但未连接到共享 daemon（bridge 127.0.0.1:4500）".to_string();
        let checks = doctor_checks(&status);
        let desktop = check(&checks, "ChatGPT Desktop");
        assert_eq!(desktop.status, CheckStatus::Fail);
        assert!(desktop.detail.contains("共享 bridge"), "{}", desktop.detail);
        assert!(
            desktop.detail.contains("cola companion desktop"),
            "{}",
            desktop.detail
        );
    }

    #[test]
    fn macos_desktop_with_an_embedded_server_fails_with_relaunch_remedy() {
        let mut status = macos_status();
        status.desktop.embedded = vec![EmbeddedChild {
            pid: 11,
            parent: 10,
            cmd: "codex app-server".to_string(),
        }];
        status.desktop.attached = Some(false);
        let checks = doctor_checks(&status);
        let desktop = check(&checks, "ChatGPT Desktop");
        assert_eq!(desktop.status, CheckStatus::Fail);
        assert!(desktop.detail.contains("内嵌 app-server"), "{}", desktop.detail);
        assert!(
            desktop.detail.contains("cola companion desktop"),
            "{}",
            desktop.detail
        );
    }

    #[test]
    fn macos_standalone_desktop_using_embedded_server_passes() {
        let mut status = macos_status();
        status.mode = "standalone".to_string();
        status.env = EnvStatus {
            key: Some("CODEX_APP_SERVER_WS_URL".to_string()),
            expected: None,
            actual: None,
            applied: Some(true),
            state: "applied".to_string(),
            detail: "CODEX_APP_SERVER_WS_URL 未设置（standalone 模式）".to_string(),
        };
        status.desktop.embedded = vec![EmbeddedChild {
            pid: 11,
            parent: 10,
            cmd: "codex app-server".to_string(),
        }];
        status.desktop.attached = Some(false);
        status.desktop.detail =
            "standalone 模式：ChatGPT Desktop (PID 10) 使用内嵌 app-server（PID 11）".to_string();
        let checks = doctor_checks(&status);
        assert_eq!(check(&checks, "ChatGPT Desktop").status, CheckStatus::Pass);
    }

    #[test]
    fn a_legacy_macos_launch_agent_fails_doctor_with_the_migration_remedy() {
        let mut status = macos_status();
        status.supervisor = SupervisorInfo {
            registered: Some(true),
            binary: Some("/Users/u/.local/bin/cola".to_string()),
            launches_companion: Some(false),
            pid: None,
        };
        let checks = doctor_checks(&status);
        let supervisor = check(&checks, "Companion Supervisor");
        assert_eq!(supervisor.status, CheckStatus::Fail);
        assert!(
            supervisor.detail.contains("cola autostart enable"),
            "{}",
            supervisor.detail
        );
        assert!(supervisor.detail.contains("LaunchAgent"), "{}", supervisor.detail);
        let text = render_status(&status);
        assert!(text.contains("旧 LaunchAgent"), "{text}");
    }

    #[test]
    fn desktop_detail_distinguishes_not_installed_from_installed_not_running() {
        let topology = DesktopTopology {
            processes: Vec::new(),
            embedded: Vec::new(),
            connections: None,
            attached: None,
        };
        let not_installed = DesktopInstallation::default();
        let detail = desktop_detail(
            platform::HostPlatform::Windows,
            Mode::Shared,
            &topology,
            4500,
            &not_installed,
            InstallationProfile::None,
        );
        assert!(detail.contains("未安装"), "{detail}");
        let installed = DesktopInstallation {
            installed: true,
            package_version: Some("26.1215.22330.0".to_string()),
            ..DesktopInstallation::default()
        };
        let detail = desktop_detail(
            platform::HostPlatform::Windows,
            Mode::Shared,
            &topology,
            4500,
            &installed,
            InstallationProfile::Both,
        );
        assert!(detail.contains("已安装"), "{detail}");
        assert!(detail.contains("26.1215.22330.0"), "{detail}");
        assert!(detail.contains("未运行"), "{detail}");
    }
}
