//! Read-only companion topology and its doctor checks. Gathering touches the
//! OS/daemon; rendering and the doctor decision are pure over the snapshot.

use serde::Serialize;

use crate::config::{self, ClientKind, Config};
use crate::status::Check;

use super::bridge;
use super::platform::{self, DesktopProcess, DesktopTopology, EmbeddedChild, EnvAction, EnvObservation};
use super::state::{self, Mode};

#[derive(Debug, Clone, Serialize)]
pub(crate) struct CompanionStatus {
    pub version: String,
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
    let (mode, mode_error) = match state::load_mode(&layout) {
        Ok(mode) => (mode, None),
        Err(error) => (Mode::Shared, Some(error.to_string())),
    };
    let action = platform::env_action(mode, port);
    let env = if let Some(error) = &mode_error {
        EnvStatus {
            key: None,
            expected: None,
            actual: None,
            applied: None,
            state: "unsupported".to_string(),
            detail: format!("companion 状态文件不可用：{error}"),
        }
    } else {
        let observation = platform::read_managed_env(&action);
        env_status(mode, &action, observation)
    };
    let pid = super::running_supervisor_pid();
    let supervisor = SupervisorInfo {
        registered: crate::autostart::is_registered(),
        binary: crate::autostart::supervisor_binary_path().map(|path| path.display().to_string()),
        pid,
    };
    let daemon = daemon_info().await;
    let exposed = platform::exposes_beyond_loopback(port);
    let (bridge_state, bridge_detail) = match platform::bridge_listener(port, &layout.companion_bridge_pid())
    {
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
    let bridge = ComponentInfo {
        state: bridge_state.to_string(),
        detail: bridge_detail,
    };
    let cola = cola_info(crate::lock_state());
    let topology = platform::desktop_topology(port);
    let desktop = DesktopInfo {
        detail: desktop_detail(mode, &topology, port),
        processes: topology.processes,
        embedded: topology.embedded,
        connections: topology.connections,
        attached: topology.attached,
    };
    CompanionStatus {
        version: crate::version::display_version(),
        mode: if mode_error.is_some() {
            "unsupported".to_string()
        } else {
            mode.as_str().to_string()
        },
        mode_error: mode_error.clone(),
        bridge_url: bridge::shared_url(port),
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

async fn daemon_info() -> DaemonInfo {
    let environment = match crate::codex::discovery::Environment::from_env() {
        Ok(environment) => environment,
        Err(error) => {
            return DaemonInfo {
                state: "error".to_string(),
                detail: error.to_string(),
                socket: None,
                app_server_version: None,
                managed_codex_version: None,
            };
        }
    };
    let socket = environment.socket().display().to_string();
    match crate::codex::discovery::discover(&environment).await {
        Ok(discovery) => match discovery.daemon {
            crate::codex::discovery::DaemonState::Running(daemon) => {
                let info = daemon.info.as_ref();
                let app_server_version = info.and_then(|info| info.app_server_version.clone());
                let managed_codex_version = info.and_then(|info| info.managed_codex_version.clone());
                let mut detail = format!("运行中：{}", daemon.socket.display());
                if let Some(version) = &app_server_version {
                    detail.push_str(&format!("（app-server {version}）"));
                }
                DaemonInfo {
                    state: "running".to_string(),
                    detail,
                    socket: Some(daemon.socket.display().to_string()),
                    app_server_version,
                    managed_codex_version,
                }
            }
            crate::codex::discovery::DaemonState::Absent { evidence } => DaemonInfo {
                state: "absent".to_string(),
                detail: evidence,
                socket: Some(socket),
                app_server_version: None,
                managed_codex_version: None,
            },
        },
        Err(error) => DaemonInfo {
            state: "error".to_string(),
            detail: error.to_string(),
            socket: Some(socket),
            app_server_version: None,
            managed_codex_version: None,
        },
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

pub(crate) fn desktop_detail(mode: Mode, topology: &DesktopTopology, port: u16) -> String {
    let running = !topology.processes.is_empty();
    let embedded: Vec<String> = topology
        .embedded
        .iter()
        .map(|child| format!("PID {}", child.pid))
        .collect();
    if !running {
        return "ChatGPT Desktop 未运行".to_string();
    }
    let pids = topology
        .processes
        .iter()
        .map(|process| format!("PID {}", process.pid))
        .collect::<Vec<_>>()
        .join(", ");
    match mode {
        Mode::Shared => {
            if !embedded.is_empty() {
                format!(
                    "ChatGPT Desktop ({pids}) 正在使用内嵌 app-server（{}）",
                    embedded.join(", ")
                )
            } else if topology.attached == Some(true) {
                format!("ChatGPT Desktop ({pids}) 已连接到共享 bridge 127.0.0.1:{port}")
            } else if topology.attached == Some(false) {
                format!("ChatGPT Desktop ({pids}) 正在运行，但未连接到共享 bridge")
            } else {
                format!("ChatGPT Desktop ({pids}) 正在运行；当前平台无法探测 bridge 连接")
            }
        }
        Mode::Standalone => {
            if topology.attached == Some(true) {
                format!("standalone 模式：ChatGPT Desktop ({pids}) 仍连接到共享 bridge")
            } else if !embedded.is_empty() {
                format!(
                    "standalone 模式：ChatGPT Desktop ({pids}) 使用内嵌 app-server（{}）",
                    embedded.join(", ")
                )
            } else {
                format!("standalone 模式：ChatGPT Desktop ({pids}) 未连接到共享 bridge")
            }
        }
    }
}

pub(crate) fn render_status(status: &CompanionStatus) -> String {
    let mut out = String::new();
    out.push_str(&format!("cola companion — {}\n", status.version));
    out.push_str(&format!("模式: {} → {}\n", status.mode, status.bridge_url));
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
    out.push_str(&format!(
        "Supervisor: {}\n",
        match (status.supervisor.pid, status.supervisor.registered) {
            (Some(pid), _) => format!("✅ 运行中 (PID {pid})"),
            (None, Some(true)) => "❌ 已注册但未运行".to_string(),
            (None, Some(false)) => "✗ 未注册".to_string(),
            (None, None) => "? 自启动状态未知".to_string(),
        }
    ));
    out.push_str(&format!("环境变量: {}\n", env_line(&status.env)));
    out.push_str(&format!(
        "Codex daemon: {}\n",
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
    out.push_str(&format!("日志: {}\n", status.log_path));
    out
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

fn mode_check(status: &CompanionStatus) -> Check {
    if let Some(error) = &status.mode_error {
        return Check::fail(
            "Companion 模式",
            format!("{error}；请使用匹配的 cola 版本或删除 `~/.cola/companion.json`"),
        );
    }
    if !status.client.codex {
        return Check::pass("Companion 模式", "当前客户端不是 Codex，跳过 Desktop 传输模式");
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

fn supervisor_check(status: &CompanionStatus) -> Check {
    match (status.supervisor.pid, status.supervisor.registered) {
        (Some(pid), _) => Check::pass("Companion Supervisor", format!("运行中 (PID {pid})")),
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
        return Check::pass("Codex daemon", "当前客户端不是 Codex，跳过 daemon 生命周期");
    }
    match status.daemon.state.as_str() {
        "running" => Check::pass("Codex daemon", status.daemon.detail.clone()),
        "absent" => Check::fail(
            "Codex daemon",
            format!(
                "未运行：{}；运行 `codex app-server daemon start`（或把 `start_server` 设为 auto 后运行 `cola companion repair`）",
                status.daemon.detail
            ),
        ),
        _ => Check::fail(
            "Codex daemon",
            format!("{}；检查 CODEX_HOME 与 `codex` 可执行文件", status.daemon.detail),
        ),
    }
}

fn version_check(status: &CompanionStatus) -> Check {
    if !status.client.codex {
        return Check::pass("Codex 版本", "当前客户端不是 Codex，跳过版本核对");
    }
    if status.daemon.state != "running" {
        return Check::warn(
            "Codex 版本",
            "daemon 未运行，无法核对 app-server 与 managed binary 版本",
        );
    }
    match (
        &status.daemon.app_server_version,
        &status.daemon.managed_codex_version,
    ) {
        (Some(server), Some(managed)) if server == managed => Check::pass(
            "Codex 版本",
            format!("app-server {server} 与 managed binary {managed} 一致"),
        ),
        (Some(server), Some(managed)) => Check::warn(
            "Codex 版本",
            format!(
                "daemon 报告 app-server {server}，managed binary 为 {managed}——重启/更新 Codex 使两者一致"
            ),
        ),
        _ => Check::warn(
            "Codex 版本",
            "daemon 版本报告缺少 appServerVersion 或 managedCodexVersion，无法核对协议兼容性",
        ),
    }
}

fn bridge_check(status: &CompanionStatus) -> Check {
    if !status.client.codex {
        return Check::pass("Companion bridge", "当前客户端不是 Codex，跳过 bridge 生命周期");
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
    let standalone = status.mode == Mode::Standalone.as_str();
    if standalone {
        if status.desktop.attached == Some(true) {
            return Check::warn(
                "ChatGPT Desktop",
                "standalone 模式但 Desktop 仍连接到共享 bridge——完全退出 Desktop 后运行 `cola companion desktop --standalone`",
            );
        }
        return Check::pass(
            "ChatGPT Desktop",
            format!("standalone 模式：{}", status.desktop.detail),
        );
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
                "未运行；打开后通过 {} 连接共享 daemon（共享模式）",
                status.bridge_url
            ),
        );
    }
    if status.desktop.attached == Some(true) {
        return Check::pass("ChatGPT Desktop", status.desktop.detail.clone());
    }
    if status.desktop.attached == Some(false) {
        return Check::fail(
            "ChatGPT Desktop",
            "Desktop 正在运行但未连接共享 bridge；完全退出后运行 `cola companion desktop` 或重新打开",
        );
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
                pid: Some(42),
            },
            daemon: DaemonInfo {
                state: "running".to_string(),
                detail: "运行中".to_string(),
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
                processes: Vec::new(),
                embedded: Vec::new(),
                connections: Some(Vec::new()),
                attached: None,
                detail: "ChatGPT Desktop 未运行".to_string(),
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
        let checks = doctor_checks(&status);
        assert_eq!(check(&checks, "ChatGPT Desktop").status, CheckStatus::Pass);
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
        assert_eq!(check(&checks, "Codex daemon").status, CheckStatus::Pass);
        assert_eq!(check(&checks, "Companion bridge").status, CheckStatus::Pass);
        assert_eq!(check(&checks, "ChatGPT Desktop").status, CheckStatus::Pass);
    }
}
