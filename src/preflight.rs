//! Shared read-only Startup-viability Preflight for `cola setup` and `cola doctor`
//! (ADR-0133). It lists configured Agent Clients, checks only the active one,
//! and never starts a runtime or spends provider tokens.

use std::ffi::OsStr;

use crate::backend::Backend;
use crate::backend::lifecycle::{ClientReport, ClientState, TurnProbe, UserClient, UserClientState};
use crate::codex::discovery::{CONTROL_DIR, CONTROL_SOCKET, Environment};
use crate::codex::preconditions::{Breakaway, Elevation, Preconditions, SocketBudget};
use crate::config::{self, ActiveClient, DEFAULT_CLIENT_ID, ServerStartPolicy};
use crate::status::{Check, CheckStatus, ConfigState, ServerStatus, probe_server_result};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct ConfiguredClient {
    pub id: String,
    pub kind: String,
    pub endpoint: String,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct PreflightReport {
    pub ready: bool,
    pub active_client: Option<String>,
    pub clients: Vec<ConfiguredClient>,
    pub checks: Vec<Check>,
}

impl PreflightReport {
    fn new(active_client: Option<String>, clients: Vec<ConfiguredClient>, checks: Vec<Check>) -> Self {
        let ready = !checks.iter().any(|check| check.status == CheckStatus::Fail);
        Self {
            ready,
            active_client,
            clients,
            checks,
        }
    }
}

/// Whether `command` resolves to an executable file on `path`.
pub(crate) fn command_on_path(command: &str, path: Option<&OsStr>) -> bool {
    let Some(path) = path else {
        return false;
    };
    let name = if cfg!(windows) {
        format!("{command}.exe")
    } else {
        command.to_string()
    };
    std::env::split_paths(path).any(|dir| crate::update::is_executable_file(&dir.join(&name)))
}

fn opencode_endpoint(url: Option<&str>) -> String {
    match url.filter(|url| !url.trim().is_empty()) {
        Some(raw) => redact_endpoint(raw),
        None => "http://localhost:4096".to_string(),
    }
}

fn redact_endpoint(raw: &str) -> String {
    if let Ok(mut url) = url::Url::parse(raw) {
        if !url.username().is_empty() || url.password().is_some() {
            let _ = url.set_username("redacted");
            let _ = url.set_password(None);
        }
        let has_path = !url.path().is_empty() && url.path() != "/";
        if has_path {
            url.set_path("/redacted");
        }
        url.set_query(None);
        url.set_fragment(None);
        let rendered = url.to_string();
        return if !has_path && rendered.ends_with('/') {
            rendered.trim_end_matches('/').to_string()
        } else {
            rendered
        };
    }
    let without_query = raw.split(['?', '#']).next().unwrap_or(raw);
    if let Some(scheme_end) = without_query.find("://") {
        let authority = &without_query[scheme_end + 3..];
        let authority = authority.split('/').next().unwrap_or(authority);
        let authority = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
        return format!("{}{}", &without_query[..scheme_end + 3], authority);
    }
    "<invalid endpoint>".to_string()
}

/// The installation-profile row for top-level `cola doctor`/`setup`. It shares
/// the companion's detection and reports the exact Desktop bundle path when an
/// installed Desktop has no usable runtime (#1459).
async fn codex_installation_check() -> Option<Check> {
    if let Ok(environment) = Environment::from_env() {
        return Some(codex_installation_check_for(&environment).await);
    }
    let desktop = crate::codex::installation::detect_desktop();
    let path_cli = crate::codex::discovery::which_client(std::path::Path::new("codex"));
    Some(codex_installation_check_fallback_with(&desktop, path_cli))
}

pub(crate) fn codex_installation_check_fallback_with(
    desktop: &crate::codex::installation::DesktopInstallation,
    path_cli: Option<std::path::PathBuf>,
) -> Check {
    let cli_installed = path_cli.is_some();
    let selected = path_cli
        .map(|path| {
            let version = crate::codex::installation::cli_version(&path);
            crate::codex::installation::SelectedCliReport {
                source: crate::codex::installation::CliSource::Cli.as_str().to_string(),
                path: path.display().to_string(),
                version,
            }
        })
        .or_else(|| {
            desktop
                .bundled_usable()
                .filter(|path| crate::update::is_executable_file(path))
                .map(|path| crate::codex::installation::SelectedCliReport {
                    source: crate::codex::installation::CliSource::DesktopBundle
                        .as_str()
                        .to_string(),
                    path: path.display().to_string(),
                    version: desktop.bundled_version.clone(),
                })
        });
    let profile = if desktop.query_error.is_some() {
        crate::codex::installation::InstallationProfile::Unknown
    } else {
        crate::codex::installation::InstallationProfile::from_installed(desktop.installed, cli_installed)
    };
    installation_check_from_parts(profile, desktop, selected)
}

pub(crate) async fn codex_installation_check_for(environment: &Environment) -> Check {
    let daemon_info = crate::codex::discovery::discover(environment)
        .await
        .ok()
        .and_then(|discovery| discovery.daemon.daemon().and_then(|daemon| daemon.info.clone()));
    codex_installation_check_from(environment, daemon_info.as_ref())
}

fn codex_installation_check_from(
    environment: &Environment,
    daemon_info: Option<&crate::codex::discovery::DaemonInfo>,
) -> Check {
    let profile = crate::codex::installation::profile_for(environment);
    let selected = crate::codex::discovery::selected_cli(environment, daemon_info).map(|(source, path)| {
        let version = crate::codex::installation::cli_version(&path);
        crate::codex::installation::SelectedCliReport {
            source: source.as_str().to_string(),
            path: path.display().to_string(),
            version,
        }
    });
    installation_check_from_parts(profile, &environment.desktop, selected)
}

fn installation_check_from_parts(
    profile: crate::codex::installation::InstallationProfile,
    desktop: &crate::codex::installation::DesktopInstallation,
    selected: Option<crate::codex::installation::SelectedCliReport>,
) -> Check {
    let bundle_path = desktop
        .bundled_binary
        .as_ref()
        .or(desktop.bundled_path.as_ref())
        .map(|path| path.display().to_string());
    crate::codex::installation::installation_check(&crate::codex::installation::InstallationCheckFacts {
        profile,
        desktop_supported: crate::codex::installation::desktop_platform_supported(),
        runtime_error: desktop.runtime_error.as_deref(),
        query_error: desktop.query_error.as_deref(),
        bundle_path: bundle_path.as_deref(),
        bundle_version: desktop.bundled_version.as_deref(),
        selected: selected.as_ref(),
    })
}

fn codex_endpoint() -> String {
    Environment::from_env()
        .map(|environment| format!("unix://{}", environment.socket().display()))
        .unwrap_or_else(|_| format!("unix://<CODEX_HOME>/{CONTROL_DIR}/{CONTROL_SOCKET}"))
}

fn configured_clients(cfg: &config::Config) -> (Option<String>, Vec<ConfiguredClient>) {
    let selected = cfg
        .bridge
        .default_client
        .clone()
        .unwrap_or_else(|| DEFAULT_CLIENT_ID.to_string());
    let codex_endpoint = codex_endpoint();
    let mut clients = vec![ConfiguredClient {
        id: DEFAULT_CLIENT_ID.to_string(),
        kind: config::ClientKind::Opencode.as_str().to_string(),
        endpoint: opencode_endpoint(cfg.opencode.url.as_deref()),
        active: selected == DEFAULT_CLIENT_ID,
    }];
    for (id, entry) in &cfg.clients {
        let (kind, endpoint) = match entry.kind.as_deref() {
            Some("opencode") => (
                "opencode".to_string(),
                opencode_endpoint(entry.opencode.url.as_deref()),
            ),
            Some("codex") => ("codex".to_string(), codex_endpoint.clone()),
            Some("acp") => ("acp".to_string(), entry.acp_endpoint_hint()),
            Some(other) => (other.to_string(), "unknown".to_string()),
            None => ("unknown".to_string(), "unknown".to_string()),
        };
        clients.push(ConfiguredClient {
            id: id.clone(),
            kind,
            endpoint,
            active: selected == *id,
        });
    }
    (Some(selected), clients)
}

fn broken_client_check(detail: String) -> Check {
    Check::fail(
        "Agent 客户端",
        format!(
            "{detail}；请运行 `cola config validate` 检查并修复配置，或参考 AI 配置指南 https://github.com/SXongin/cola/blob/main/docs/ai-setup.md"
        ),
    )
}

/// The shared read-only local Agent Client preflight. `check_turn` is true only
/// for `cola doctor`; `include_turn_row` distinguishes doctor's turn row from
/// setup's narrower report.
pub(crate) async fn local_preflight(
    state: &ConfigState,
    client: Option<&dyn Backend>,
    check_turn: bool,
    include_turn_row: bool,
) -> PreflightReport {
    let Some(cfg) = state.cfg() else {
        let detail = state.load_error().unwrap_or_else(|| "未找到配置文件".to_string());
        return PreflightReport::new(None, Vec::new(), vec![broken_client_check(detail)]);
    };
    preflight_config(cfg, None, client, check_turn, include_turn_row, true).await
}

/// The shared read-only Startup-viability Preflight for an explicit target
/// Agent Client from a candidate `Config` (ADR-0145). The composition root
/// supplies `client`, the target's read-only probe; this evaluator never
/// names a concrete adapter. `active_client` reports the target id, and a
/// mismatch between the candidate's active client and `target_id` is a failed
/// check. The top-level installation-profile row remains a `setup`/`doctor`
/// addition.
pub(crate) async fn preflight_for_target(
    cfg: &config::Config,
    target_id: &str,
    client: Option<&dyn Backend>,
    check_turn: bool,
    include_turn_row: bool,
) -> PreflightReport {
    preflight_config(cfg, Some(target_id), client, check_turn, include_turn_row, false).await
}

async fn preflight_config(
    cfg: &config::Config,
    target_id: Option<&str>,
    client: Option<&dyn Backend>,
    check_turn: bool,
    include_turn_row: bool,
    include_installation: bool,
) -> PreflightReport {
    let (selected, clients) = configured_clients(cfg);
    match cfg.active_client() {
        Err(error) => {
            let active_client = target_id.map(str::to_string).or(selected);
            PreflightReport::new(
                active_client,
                clients,
                vec![broken_client_check(error.to_string())],
            )
        }
        Ok(active) => {
            if let Some(target) = target_id
                && active.id != target
            {
                return PreflightReport::new(
                    Some(target.to_string()),
                    clients,
                    vec![broken_client_check(format!(
                        "候选配置的活动客户端为 `{}`（kind = {}），不是请求的目标 Agent 客户端 `{target}`",
                        active.id,
                        active.kind.as_str()
                    ))],
                );
            }
            let mut checks = vec![Check::pass(
                "Agent 客户端",
                format!("{} (kind = {})", active.id, active.kind.as_str()),
            )];
            let preconditions = matches!(active.kind, config::ClientKind::Codex)
                .then(codex_preconditions)
                .flatten();
            checks.extend(
                client_branch_checks(&active, client, check_turn, include_turn_row, preconditions).await,
            );
            if include_installation
                && matches!(active.kind, config::ClientKind::Codex)
                && let Some(check) = codex_installation_check().await
            {
                checks.push(check);
            }
            let active_client = Some(match target_id {
                Some(target) => target.to_string(),
                None => active.id,
            });
            PreflightReport::new(active_client, clients, checks)
        }
    }
}

fn render_mark(status: CheckStatus) -> &'static str {
    match status {
        CheckStatus::Pass => "✅",
        CheckStatus::Warn => "⚠️",
        CheckStatus::Fail => "❌",
    }
}

pub(crate) fn render_preflight(report: &PreflightReport) -> String {
    let mut out = String::from("本地 Agent 客户端预检\n");
    out.push_str("已配置的 Agent 客户端:\n");
    for client in &report.clients {
        let active = if client.active { "（当前）" } else { "" };
        out.push_str(&format!(
            "  - {} ({}) → {}{active}\n",
            client.id, client.kind, client.endpoint
        ));
    }
    if let Some(active) = &report.active_client {
        out.push_str(&format!("活动客户端: {active}\n"));
    }
    for check in &report.checks {
        out.push_str(&format!(
            "{} {}: {}\n",
            render_mark(check.status),
            check.label,
            check.detail
        ));
    }
    if report.ready {
        out.push_str("✅ 本地 Agent 客户端已就绪\n");
    } else {
        out.push_str("❌ 本地 Agent 客户端尚未就绪\n");
    }
    out
}

fn policy_label(policy: ServerStartPolicy) -> &'static str {
    match policy {
        ServerStartPolicy::Auto => "auto",
        ServerStartPolicy::Never => "never",
        ServerStartPolicy::Eager => "eager",
    }
}

pub(crate) async fn client_branch_checks(
    active: &ActiveClient,
    client: Option<&dyn Backend>,
    check_turn: bool,
    include_turn_row: bool,
    preconditions: Option<Preconditions>,
) -> Vec<Check> {
    match active.kind {
        config::ClientKind::Codex => {
            let start_server = active
                .codex()
                .map(|settings| settings.connection.start_server)
                .unwrap_or_default();
            codex_checks(
                client,
                check_turn,
                include_turn_row,
                preconditions.as_ref(),
                start_server,
            )
            .await
        }
        config::ClientKind::Opencode => {
            let start_server = active
                .opencode()
                .map(|settings| settings.start_server)
                .unwrap_or_default();
            opencode_checks(client, start_server).await
        }
        config::ClientKind::Acp => acp_checks(active, client, include_turn_row || check_turn).await,
    }
}

/// ACP's preflight rows: command resolution always; in `cola doctor`, also the
/// explicit initialize probe. Setup and `/client` preflight never spawn.
async fn acp_checks(
    active: &ActiveClient,
    client: Option<&dyn Backend>,
    include_initialize: bool,
) -> Vec<Check> {
    let Some(settings) = active.acp() else {
        return vec![Check::fail(
            "ACP 命令",
            "活动 ACP Agent Client 缺少启动配置；请运行 `cola config validate` 检查",
        )];
    };
    let resolved = crate::acp::resolve_command(&settings.command, std::env::var_os("PATH").as_deref());
    let mut checks = Vec::new();
    match &resolved {
        Some(path) => checks.push(Check::pass(
            "ACP 命令",
            format!(
                "{}（解析为 {}，参数 {}）",
                settings.command,
                path.display(),
                settings.args.len()
            ),
        )),
        None => checks.push(Check::fail(
            "ACP 命令",
            format!(
                "无法解析 ACP Agent 命令 `{}`；请安装该程序或把 `command`/`env` 配成可执行的路径",
                settings.command
            ),
        )),
    }
    if include_initialize {
        checks.push(acp_initialize_check(active, client).await);
    }
    checks
}

async fn acp_initialize_check(active: &ActiveClient, client: Option<&dyn Backend>) -> Check {
    let command = active
        .acp()
        .map(|settings| settings.command_line())
        .unwrap_or_default();
    let Some(client) = client else {
        return Check::fail("ACP 初始化", format!("无法构建 ACP 客户端（命令 `{command}`）"));
    };
    let never_busy = || false;
    let request = crate::backend::EnsureAttached {
        allow_spawn: true,
        heal_when_busy: false,
        busy: &never_busy,
        boot: false,
    };
    match client.ensure_attached(request).await {
        Ok(crate::backend::AttachOutcome::Attached) => match client.client_report().await {
            Some(report) if report.state == ClientState::Attached => Check::pass(
                "ACP 初始化",
                format!(
                    "{}；agent {}，version {}，{}",
                    report.detail,
                    report
                        .capabilities
                        .iter()
                        .find(|capability| capability.name == "agent")
                        .map(|capability| capability.value.as_str())
                        .unwrap_or("unknown"),
                    report.version.as_deref().unwrap_or("unknown"),
                    report.surface_source.as_deref().unwrap_or("protocol unknown")
                ),
            ),
            Some(report) => Check::fail(
                "ACP 初始化",
                format!("ACP Agent 未处于已初始化状态：{}", report.detail),
            ),
            None => Check::fail("ACP 初始化", "ACP 客户端没有返回诊断报告".to_string()),
        },
        Ok(crate::backend::AttachOutcome::Serverless) => Check::fail(
            "ACP 初始化",
            format!("ACP Agent `{command}` 未启动；初始化没有发生"),
        ),
        Ok(crate::backend::AttachOutcome::Inconclusive { url, evidence }) => Check::fail(
            "ACP 初始化",
            format!("ACP Agent `{command}` 状态未知（{url}）：{evidence}"),
        ),
        Err(error) => Check::fail("ACP 初始化", format!("ACP Agent `{command}` 初始化失败：{error}")),
    }
}

pub(crate) fn opencode_server_check(
    server: Option<&ServerStatus>,
    start_server: ServerStartPolicy,
    binary_ok: bool,
) -> Check {
    match server {
        Some(server) => match &server.generation {
            Some(generation) => Check::pass(
                "共享 OpenCode 服务器",
                format!("{} (世代 {generation})", server.url),
            ),
            None => Check::fail(
                "共享 OpenCode 服务器",
                format!(
                    "{} 世代未知：无法连接或探测失败：{}；请检查共享 OpenCode 服务器（`cola doctor` 可查看详情）",
                    server.url, server.evidence
                ),
            ),
        },
        None if start_server.spawns_when_needed() => {
            if binary_ok {
                Check::warn(
                    "共享 OpenCode 服务器",
                    format!(
                        "未发现共享 OpenCode 服务器（提示：当前未运行；按 `start_server = \"{}\"` \
                         cola 在需要时会启动它）",
                        policy_label(start_server)
                    ),
                )
            } else {
                Check::fail(
                    "共享 OpenCode 服务器",
                    format!(
                        "未发现共享 OpenCode 服务器，且缺少 `opencode` 二进制，无法按 \
                         `start_server = \"{}\"` 启动",
                        policy_label(start_server)
                    ),
                )
            }
        }
        None => Check::fail(
            "共享 OpenCode 服务器",
            "未发现共享 OpenCode 服务器，且 `start_server = \"never\"`（attach-only）；\
             请先手动启动服务器，或把配置改为 `start_server = \"auto\"`"
                .to_string(),
        ),
    }
}

async fn opencode_checks(client: Option<&dyn Backend>, start_server: ServerStartPolicy) -> Vec<Check> {
    let probed = probe_server_result(client).await;
    let binary_required = matches!(&probed, Ok(None)) && start_server.spawns_when_needed();
    let binary = binary_check_for(opencode_daemon_path(), std::env::var_os("PATH"), binary_required);
    let binary_ok = binary.status == CheckStatus::Pass;
    let server_check = match &probed {
        Ok(server) => opencode_server_check(server.as_ref(), start_server, binary_ok),
        Err(error) => Check::fail(
            "共享 OpenCode 服务器",
            format!("无法读取进程表，未能发现共享 OpenCode 服务器：{error}；请检查系统进程状态后重试"),
        ),
    };
    let multi = match &probed {
        Ok(server) => multiple_servers_check(server.as_ref()),
        Err(_) => Check::warn("多个默认存储服务器", "无法读取进程表，无法确认共享服务器数量"),
    };
    vec![binary, server_check, multi]
}

/// The Codex branch of the preflight: Windows preconditions first, then the
/// runtime report and (for doctor) the real-turn probe.
pub(crate) async fn codex_checks(
    client: Option<&dyn Backend>,
    check_turn: bool,
    include_turn_row: bool,
    preconditions: Option<&Preconditions>,
    start_server: ServerStartPolicy,
) -> Vec<Check> {
    let mut checks = Vec::new();
    if let Some(preconditions) = preconditions {
        checks.extend(windows_precondition_checks(preconditions));
        if !preconditions.allows_diagnostics() {
            checks.push(Check::warn(
                "Codex 诊断",
                "Windows app-server daemon 前置条件未满足，已跳过 app-server daemon 发现、连接和回合探测（不会尝试启动 app-server daemon）。修正上面的 ❌ 后重试",
            ));
            return checks;
        }
    }

    let token_unknown =
        preconditions.is_some_and(|preconditions| matches!(&preconditions.elevation, Elevation::Unknown(_)));
    let start_blocked = preconditions.and_then(Preconditions::start_refusal).is_some();
    let report = match client {
        Some(client) => client.client_report().await,
        None => None,
    };
    let turn = if token_unknown {
        include_turn_row.then(|| TurnProbe::NotAttempted {
            detail: "Windows 令牌提升状态不可读；已跳过真实回合探测，以免在无法确认权限的 daemon \
                     上写入或产生 provider 费用。修正令牌查询后重试"
                .to_string(),
        })
    } else if check_turn {
        match client {
            Some(client) => Some(client.probe_turn().await),
            None => Some(TurnProbe::NotAttempted {
                detail: "no client could be built".to_string(),
            }),
        }
    } else {
        None
    };
    checks.extend(codex_client_checks(
        report.as_ref(),
        turn.as_ref(),
        start_server,
        include_turn_row,
        !start_blocked,
    ));
    checks
}

pub(crate) fn codex_preconditions() -> Option<Preconditions> {
    #[cfg(windows)]
    {
        let environment = crate::codex::discovery::Environment::from_env().ok();
        Some(crate::codex::preconditions::probe(environment.as_ref()))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

pub(crate) fn windows_precondition_checks(preconditions: &Preconditions) -> Vec<Check> {
    let mut checks = Vec::with_capacity(3);
    checks.push(match &preconditions.elevation {
        Elevation::NotElevated => Check::pass("Windows 权限令牌", "非提升令牌（当前进程不是管理员）"),
        Elevation::Elevated => Check::fail(
            "Windows 权限令牌",
            preconditions
                .elevation_instruction()
                .expect("an elevated token carries its instruction"),
        ),
        Elevation::Unknown(detail) => Check::warn(
            "Windows 权限令牌",
            format!(
                "无法读取当前进程的令牌提升状态：{detail}。无法证明它不是管理员；只读诊断仍会\
                 运行，但不会尝试启动 app-server daemon。请从非管理员终端启动 cola 后重试"
            ),
        ),
    });
    checks.push(match &preconditions.breakaway {
        Breakaway::Allowed => Check::pass(
            "Windows 启动器",
            "允许创建 breakaway 子进程（`daemon start` 可以脱离启动器的 job）",
        ),
        Breakaway::Rejected => Check::fail(
            "Windows 启动器",
            preconditions
                .breakaway_instruction()
                .expect("a rejected launcher carries its instruction"),
        ),
        Breakaway::Unavailable(detail) => Check::warn(
            "Windows 启动器",
            format!("无法执行 breakaway 探测：{detail}；这不影响 attach 到已有 app-server daemon"),
        ),
        Breakaway::Skipped(reason) => Check::warn(
            "Windows 启动器",
            format!("未执行 breakaway 探测：{reason}（前置条件已阻止启动 app-server daemon）"),
        ),
    });
    checks.push(match &preconditions.socket {
        SocketBudget::Fits { path, length, limit } => Check::pass(
            "Windows 控制套接字路径",
            format!("按 app-server daemon 的规范化路径测量：`{path}` 共 {length} 字节（上限 {limit} 字节，含终止 NUL）"),
        ),
        SocketBudget::TooLong { .. } | SocketBudget::Unusable { .. } => Check::fail(
            "Windows 控制套接字路径",
            preconditions
                .socket_instruction()
                .expect("an unusable control path carries its instruction"),
        ),
        SocketBudget::Unlocalized(detail) => Check::warn(
            "Windows 控制套接字路径",
            format!("无法定位 CODEX_HOME：{detail}；无法检查控制套接字路径"),
        ),
    });
    checks
}

pub(crate) fn codex_client_checks(
    report: Option<&ClientReport>,
    turn: Option<&TurnProbe>,
    start_server: ServerStartPolicy,
    include_turn_row: bool,
    start_allowed: bool,
) -> Vec<Check> {
    let mut checks = Vec::new();
    let Some(report) = report else {
        let reason = "无法构建 Codex 客户端（缺少 CODEX_HOME 或 home 目录）";
        checks.push(Check::warn("Codex 二进制", reason.to_string()));
        checks.push(Check::fail(
            "Codex daemon",
            format!("{reason}；无法发现共享 daemon。请设置 CODEX_HOME 或 home 目录后重试"),
        ));
        checks.push(Check::fail(
            "Codex 连接",
            format!("{reason}；无法检查连接。请设置 CODEX_HOME 或 home 目录后重试"),
        ));
        checks.push(Check::warn("Codex 本地客户端", "未知：没有客户端报告"));
        if include_turn_row {
            checks.push(turn_check(turn));
        }
        return checks;
    };

    let policy_spawn = start_server.spawns_when_needed();
    let binary_present = report.client_binary.is_some();
    checks.push(codex_binary_check(report, policy_spawn));
    checks.extend(codex_runtime_checks(
        report,
        start_server,
        start_allowed,
        binary_present,
    ));
    checks.push(local_client_check(report));
    if report.state == ClientState::Attached {
        checks.push(agent_questions_check(report));
    }
    if include_turn_row {
        checks.push(turn_check(turn));
    }
    checks
}

fn codex_binary_check(report: &ClientReport, can_spawn: bool) -> Check {
    match &report.client_binary {
        Some(binary) => Check::pass("Codex 二进制", binary.clone()),
        None if report.state == ClientState::Absent && can_spawn => Check::fail(
            "Codex 二进制",
            "PATH 中未找到 `codex`；启动 app-server daemon 需要它（attach 到已有 daemon 不受影响）。\
             请安装 codex 或设置 PATH，或用 `start_server = \"never\"` 并先手动启动 daemon"
                .to_string(),
        ),
        None => Check::warn(
            "Codex 二进制",
            "PATH 中未找到 `codex`（attach 到已有 daemon 不受影响；启动 daemon 或本地 TUI 需要它）"
                .to_string(),
        ),
    }
}

fn codex_runtime_checks(
    report: &ClientReport,
    start_server: ServerStartPolicy,
    start_allowed: bool,
    binary_present: bool,
) -> Vec<Check> {
    let policy_spawn = start_server.spawns_when_needed();
    let can_spawn = policy_spawn && start_allowed;
    let spawnable_absent = report.state == ClientState::Absent && can_spawn && binary_present;
    let daemon_running = matches!(report.state, ClientState::Attached | ClientState::Unattached);
    let daemon_detail = match report.runtime_binary.as_deref() {
        Some(binary) => format!("{}；运行时二进制 {binary}", report.detail),
        None => report.detail.clone(),
    };
    let daemon = if daemon_running {
        Check::pass("Codex daemon", daemon_detail)
    } else if spawnable_absent {
        Check::warn(
            "Codex daemon",
            format!(
                "未发现共享 Codex daemon：{}（提示：当前未运行；按 `start_server = \"{}\"` \
                 cola 在需要时会运行 `codex app-server daemon start` 启动它）",
                report.detail,
                policy_label(start_server)
            ),
        )
    } else {
        let reason = if policy_spawn && !start_allowed {
            "Windows daemon 前置条件未满足，无法启动 daemon；请修正后重试"
        } else if policy_spawn && !binary_present {
            "且缺少 `codex` 二进制，无法启动 daemon"
        } else {
            "请运行 `codex app-server daemon start`，并用 `--remote` 让你的客户端连接到它\
             （`start_server = \"never\"` 只禁止 cola 启动 daemon，不会让缺失的 daemon 变成可用）"
        };
        Check::fail(
            "Codex daemon",
            format!("未发现共享 Codex daemon：{}。{reason}", report.detail),
        )
    };
    let connection = match &report.state {
        ClientState::Attached => Check::pass(
            "Codex 连接",
            format!(
                "{}；{}",
                report
                    .version
                    .as_deref()
                    .map(|version| format!("app-server {version}"))
                    .unwrap_or_else(|| "版本未知".to_string()),
                report.surface_source.as_deref().unwrap_or("surface 未报告")
            ),
        ),
        ClientState::Unattached => {
            Check::fail("Codex 连接", format!("daemon 存在但无法连接：{}", report.detail))
        }
        ClientState::Absent if spawnable_absent => Check::warn(
            "Codex 连接",
            "daemon 未运行，cola 将在需要时启动并连接它（当前未启动）",
        ),
        ClientState::Absent => Check::fail(
            "Codex 连接",
            format!(
                "无 daemon 可连接：{}。启动 daemon 后 cola 会连接；用 \
                 `codex --remote unix://<control socket>` 让本地客户端共享同一 daemon",
                report.detail
            ),
        ),
    };
    vec![daemon, connection]
}

pub(crate) fn agent_questions_check(report: &ClientReport) -> Check {
    let state = report
        .capabilities
        .iter()
        .find(|capability| capability.name == "agent_questions")
        .map(|capability| capability.value.as_str())
        .unwrap_or("unknown");
    match state {
        "enabled" => Check::pass(
            "Codex 提问",
            "`default_mode_request_user_input` 已启用；agent 的提问请求 \
             （item/tool/requestUserInput）会以 Feishu 问题卡片到达"
                .to_string(),
        ),
        "off" => Check::warn(
            "Codex 提问",
            "`default_mode_request_user_input` 未启用。在 ~/.codex/config.toml 中加入 \
             `[features] default_mode_request_user_input = true`，然后重启 daemon 和 TUI；\
             否则模型只会在文本中提问，不会发送 item/tool/requestUserInput。\
             MCP elicitation（mcpServer/elicitation/request）不受影响"
                .to_string(),
        ),
        _ => Check::warn(
            "Codex 提问",
            "无法读取 `default_mode_request_user_input` 的状态（experimentalFeature/list \
             不可用、超时或未列出该特性）；这不影响其他检查"
                .to_string(),
        ),
    }
}

pub(crate) fn unverified_proof_hint(platform: &str) -> &'static str {
    match platform {
        "macos" => "在有 `lsof` 的 macOS 上，持有到该 socket 的连接可由客户端 socket 的 peer 地址证实",
        "linux" => {
            "在有 `/proc` 与 `ss` 的 Linux 上，以 `codex --remote unix://…` 启动且持有连接时，\
             可由打开的描述符证实"
        }
        "windows" => {
            "Windows 只提供进程身份与 `--remote` argv，没有套接字描述符或 peer 地址证据\
             （not hard-proven）"
        }
        _ => "此平台没有套接字描述符或 peer 地址证据（not hard-proven）",
    }
}

pub(crate) fn local_client_check(report: &ClientReport) -> Check {
    let unsupported: Vec<&UserClient> = report
        .user_clients
        .iter()
        .filter(|client| {
            matches!(
                client.state,
                UserClientState::Embedded | UserClientState::Unreachable
            )
        })
        .collect();
    if !unsupported.is_empty() {
        let listed = unsupported
            .iter()
            .map(|client| format!("PID {} ({})：{}", client.pid, client.binary, client.detail))
            .collect::<Vec<_>>()
            .join("；");
        return Check::fail(
            "Codex 本地客户端",
            format!(
                "{listed}。它无法与共享 daemon 共享线程；请启动 \
                 `codex app-server daemon start`，并用 `--remote` 把你的客户端指向该 daemon"
            ),
        );
    }
    let unverified: Vec<&UserClient> = report
        .user_clients
        .iter()
        .filter(|client| client.state == UserClientState::Unverified)
        .collect();
    if !unverified.is_empty() {
        let listed = unverified
            .iter()
            .map(|client| format!("PID {} ({})：{}", client.pid, client.binary, client.detail))
            .collect::<Vec<_>>()
            .join("；");
        let hint = if listed.contains("not hard-proven") {
            String::new()
        } else {
            format!("；{}", unverified_proof_hint(std::env::consts::OS))
        };
        return Check::warn(
            "Codex 本地客户端",
            format!(
                "{listed}。无法证明它已连接到共享 app-server daemon{hint}（app-server daemon: {}）",
                report.endpoint
            ),
        );
    }
    let attached: Vec<&UserClient> = report
        .user_clients
        .iter()
        .filter(|client| client.state == UserClientState::Attached)
        .collect();
    if !attached.is_empty() {
        let listed = attached
            .iter()
            .map(|client| format!("PID {} ({})", client.pid, client.binary))
            .collect::<Vec<_>>()
            .join("；");
        return Check::pass(
            "Codex 本地客户端",
            format!("{listed} 已连接到 {}", report.endpoint),
        );
    }
    Check::pass(
        "Codex 本地客户端",
        "未发现本地 Codex 客户端；Feishu-only 部署不需要本地客户端".to_string(),
    )
}

const TURN_CHECK_SIDE_EFFECT: &str =
    "doctor 在共享 daemon 上创建并删除了一个临时线程，可能产生 provider 费用；`--no-turn-check` 可跳过";

pub(crate) fn turn_check(turn: Option<&TurnProbe>) -> Check {
    match turn {
        None => Check::warn(
            "Codex 回合",
            format!(
                "已按 `--no-turn-check` 跳过；默认会验证配置的 provider 能否完成一次真实回合（{TURN_CHECK_SIDE_EFFECT}）"
            ),
        ),
        Some(TurnProbe::Passed { detail, cleanup }) => match cleanup {
            None => Check::pass("Codex 回合", format!("{detail}（{TURN_CHECK_SIDE_EFFECT}）")),
            Some(cleanup) => Check::warn(
                "Codex 回合",
                format!("{detail}；但探针未能清理自己的线程：{cleanup}（{TURN_CHECK_SIDE_EFFECT}）"),
            ),
        },
        Some(TurnProbe::Failed { detail }) => {
            Check::fail("Codex 回合", format!("{detail}（{TURN_CHECK_SIDE_EFFECT}）"))
        }
        Some(TurnProbe::NotAttempted { detail }) => Check::warn("Codex 回合", detail.clone()),
    }
}

pub(crate) fn multiple_servers_check(server: Option<&ServerStatus>) -> Check {
    match server {
        None => Check::pass("多个默认存储服务器", "未发现共享服务器"),
        Some(s) if s.other_servers.is_empty() => {
            Check::pass("多个默认存储服务器", format!("仅 {} (PID {})", s.url, s.pid))
        }
        Some(s) => Check::warn(
            "多个默认存储服务器",
            format!(
                "canonical {} (PID {})；忽略 {}",
                s.url,
                s.pid,
                crate::status::server_list(&s.other_servers)
            ),
        ),
    }
}

pub(crate) enum SearchPath {
    Known { value: String, label: &'static str },
    Unknown { base: Option<String> },
    Caller,
}

fn opencode_daemon_path() -> SearchPath {
    if let Some(value) = crate::running_daemon_pid()
        .and_then(crate::process::environ)
        .and_then(|env| {
            env.into_iter()
                .rev()
                .find_map(|kv| kv.strip_prefix("PATH=").map(str::to_string))
        })
    {
        return SearchPath::Known {
            value,
            label: "运行中 daemon 的 PATH",
        };
    }
    match crate::autostart::supervisor_path() {
        crate::autostart::SupervisorPath::NotRegistered => SearchPath::Caller,
        crate::autostart::SupervisorPath::Known(value) => SearchPath::Known {
            value,
            label: "自启动 PATH",
        },
        crate::autostart::SupervisorPath::Unknown { base } => SearchPath::Unknown { base },
    }
}

pub(crate) fn binary_check_for(
    search: SearchPath,
    caller_path: Option<std::ffi::OsString>,
    required: bool,
) -> Check {
    let (value, label) = match search {
        SearchPath::Caller => {
            return match which_opencode_in(caller_path.as_deref()) {
                Some(p) => Check::pass("opencode 二进制", p.display().to_string()),
                None => {
                    let detail = if required {
                        "PATH 中未找到 `opencode`（启动 OpenCode 服务器需要它；请安装 opencode，\
                         或把 `start_server` 设为 `never` 并先手动启动服务器）"
                            .to_string()
                    } else {
                        "PATH 中未找到 `opencode`（eager/lazy 启动会失败；attach 到已有服务器不受影响）"
                            .to_string()
                    };
                    if required {
                        Check::fail("opencode 二进制", detail)
                    } else {
                        Check::warn("opencode 二进制", detail)
                    }
                }
            };
        }
        SearchPath::Known { value, label } => (value, label),
        SearchPath::Unknown { base } => {
            let mut detail = "无法确定自启动 PATH（`systemctl show` 超时或不可用）".to_string();
            if let Some(base) = base {
                detail.push_str(&format!("；unit 文件声明 {base}，但 drop-in 可能覆盖它"));
            }
            if let Some(p) = which_opencode_in(caller_path.as_deref()) {
                detail.push_str(&format!(
                    "；当前 PATH 在 {} 找到了它，但 daemon 的 PATH 未知",
                    p.display()
                ));
            }
            if required {
                detail.push_str("；启动 OpenCode 服务器需要它");
                return Check::fail("opencode 二进制", detail);
            }
            return Check::warn("opencode 二进制", detail);
        }
    };
    let searched = std::ffi::OsStr::new(&value);
    let mismatch = caller_path.as_deref() != Some(searched);
    match which_opencode_in(Some(searched)) {
        Some(p) => {
            let mut detail = format!("{}（{label}：{value}）", p.display());
            if mismatch {
                detail.push_str("；当前 shell 的 PATH 不同");
            }
            Check::pass("opencode 二进制", detail)
        }
        None => {
            let mut detail = if required {
                format!("{label} 中未找到 `opencode`（启动 OpenCode 服务器需要它）；搜索的是 {value}")
            } else {
                format!(
                    "{label} 中未找到 `opencode`（eager/lazy 启动会失败；attach 到已有服务器不受影响）；搜索的是 {value}"
                )
            };
            if let Some(p) = which_opencode_in(caller_path.as_deref()) {
                detail.push_str(&format!(
                    "；当前 PATH 在 {} 找到了它——重新运行 `cola autostart enable` 或把该目录加入自启动 PATH",
                    p.display()
                ));
            }
            if required {
                Check::fail("opencode 二进制", detail)
            } else {
                Check::warn("opencode 二进制", detail)
            }
        }
    }
}

pub(crate) fn which_opencode_in(path: Option<&std::ffi::OsStr>) -> Option<std::path::PathBuf> {
    for dir in std::env::split_paths(path?) {
        for name in OPENCODE_BIN_NAMES {
            let candidate = dir.join(name);
            if crate::update::is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(windows)]
pub(crate) const OPENCODE_BIN_NAMES: &[&str] = &["opencode.exe"];
#[cfg(not(windows))]
pub(crate) const OPENCODE_BIN_NAMES: &[&str] = &["opencode"];
