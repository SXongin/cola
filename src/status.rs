//! `cola status` and `cola doctor`: read-only introspection of a cola
//! installation (ADR-0081).
//!
//! The CLI's job is lifecycle and introspection; the Feishu slash commands own
//! session control. `status` is a fast, config-light snapshot — it resolves what
//! it can and reports the rest as absent instead of failing — while `doctor`
//! runs the environment checks a support request needs (config, Feishu
//! credentials, the client binary and runtime, the singleton lock, the
//! autostart binary path) and exits non-zero when a check fails.
//!
//! Both report the **active Agent Client** through the neutral
//! [`crate::backend::ServerLifecycle`] seam (ADR-0090 decisions 3/5): its id and
//! kind from the config, and its endpoint, attachment, capabilities and local
//! clients from the adapter's own [`crate::backend::ServerLifecycle::client_report`].
//! The one check that writes to a runtime cola does not own — a real turn
//! proving the configured provider works — runs by default, bounded at **60
//! seconds**. ADR-0090 decision 3 makes that evidence the support criterion: a
//! doctor that skipped it could pass while every turn died. The user invoked
//! `doctor` explicitly, so the probe's write (a scratch thread on the shared
//! daemon, deleted afterwards, possible provider spend) is part of the
//! diagnostic's contract. The check text names that side effect;
//! `--no-turn-check` opts out, and `--check-turn` remains a hidden no-op alias
//! for older scripts.
//!
//! Neither command takes the Singleton Lock: they must work while cola runs, and
//! against a broken install where cola cannot run at all.

use std::path::{Path, PathBuf};

use crate::backend::Backend;
use crate::backend::lifecycle::{ClientState, UserClient, UserClientState};
use crate::config::{self, Config};
use crate::feishu::manifest;
use crate::feishu::readback::{ApiReadError, AppInfo, AppVersionInfo, READBACK_TIMEOUT, ScopeGrant};
use crate::update::InstallChannel;

/// Everything `cola status` prints, gathered from the machine. The pure
/// renderers take this by reference; gathering is the process/OS boundary.
#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    pub version: String,
    pub channel: String,
    /// PID of the live cola daemon (the Singleton Lock holder), if any.
    pub running_pid: Option<i32>,
    pub autostart: AutostartStatus,
    /// Whether the bot is claimed; `None` when the access file could not be
    /// inspected (no config).
    pub claimed: Option<bool>,
    pub host: Option<String>,
    /// The access file's declared version when this build refused it. Reported
    /// instead of "unclaimed": the file may still name a Host, and the process
    /// must not write over it.
    pub access_unsupported: Option<String>,
    pub config_path: Option<PathBuf>,
    /// Whether the resolved config file parsed. `false` with a path present is
    /// a broken config; `false` with no path is "no config found".
    pub config_ok: bool,
    pub log_path: PathBuf,
    /// The `[opencode] generation` override spelling (`auto`/`v1`/`v2`),
    /// reported even when no server is running so a script can read it.
    pub generation_override: String,
    /// The active Agent Client (ADR-0090 decision 5): its configured id and
    /// kind, plus what this process could diagnose about it. `None` only when
    /// the config cannot resolve an active client.
    pub client: Option<ClientStatus>,
    pub server: Option<ServerStatus>,
}

/// The client-scoped rows `cola status` reports (ADR-0090 decision 3, ticket
/// #883): which client is active, which attachment was found, and what the
/// connection advertised. Neutral — no adapter type is named here.
#[derive(Debug, Clone, PartialEq)]
pub struct ClientStatus {
    /// The configured id (`default` for the implicit `[opencode]` client).
    pub id: String,
    /// The adapter `kind` (`opencode` / `codex` / `acp`).
    pub kind: String,
    /// The endpoint the client targets, even when it is absent.
    pub endpoint: String,
    /// `attached` / `unattached` / `absent` / `unknown`, for scripts.
    pub state: String,
    /// The evidence for `state` — a daemon's report, or why it is absent.
    pub detail: String,
    /// The binary the runtime runs, when it can be learned.
    pub runtime_binary: Option<String>,
    /// The client binary a spawn would use, when it can be found.
    pub client_binary: Option<String>,
    pub version: Option<String>,
    pub platform: Option<String>,
    pub surface_source: Option<String>,
    pub capabilities: Vec<ClientCapability>,
    pub user_clients: Vec<ClientProcess>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClientCapability {
    pub name: String,
    pub value: String,
}

/// One local process using the active client, and what is proven about it.
#[derive(Debug, Clone, PartialEq)]
pub struct ClientProcess {
    pub pid: i32,
    pub binary: String,
    /// `attached` / `embedded` / `unverified` / `unreachable`.
    pub state: String,
    pub detail: String,
}

/// The registered boot-time launcher, as far as it can be read.
#[derive(Debug, Clone, PartialEq)]
pub struct AutostartStatus {
    /// `None` when the registration query could not answer (a timed-out
    /// `reg query` on Windows) — never reported as "not registered".
    pub registered: Option<bool>,
    /// `None` when the activation query could not answer — never reported as
    /// "inactive".
    pub active: Option<bool>,
    /// The binary the installed supervisor would start.
    pub binary: Option<PathBuf>,
}

/// The shared OpenCode server cola would attach to.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerStatus {
    pub url: String,
    pub pid: i32,
    /// The generation the attach probe resolved (`v1`/`v2`), `None` when the
    /// probe was inconclusive (never guessed).
    pub generation: Option<String>,
    /// The probe's evidence — the detail line when the generation is unknown.
    pub evidence: String,
    /// Other eligible default-store servers cola is *not* attached to, in
    /// deterministic order. Non-empty means more than one shared server is
    /// running; cola picks one canonical and never aggregates (ADR-0085).
    pub other_servers: Vec<OtherServer>,
}

/// One eligible default-store server that is not the canonical pick.
#[derive(Debug, Clone, PartialEq)]
pub struct OtherServer {
    pub url: String,
    pub pid: i32,
}

/// The install channel as a stable CLI spelling.
fn channel_label(channel: InstallChannel) -> &'static str {
    match channel {
        InstallChannel::GitHub => "github",
        InstallChannel::Cargo => "cargo",
    }
}

/// The config's resolved path plus its parse result — the pair every
/// introspection command needs. Bundled so `gather`/`doctor_checks` take one
/// argument instead of three that always travel together.
pub struct ConfigState {
    pub path: Option<PathBuf>,
    loaded: Option<anyhow::Result<Config>>,
}

impl ConfigState {
    /// Resolve and load from the ambient environment (`cola config`'s lookup).
    /// A missing file is `loaded: None`; a broken one is `loaded: Some(Err)` —
    /// neither is an error here.
    pub fn from_env(explicit: Option<&str>) -> Self {
        let path = config::resolve_path_from_env(explicit);
        let loaded = path.as_deref().map(config::load);
        Self { path, loaded }
    }

    /// Resolve and load one explicit config path. Setup uses this after it has
    /// written the config so its preflight reads the committed file, not a
    /// stale environment lookup.
    pub fn from_path(path: &Path) -> Self {
        let path = Some(path.to_path_buf());
        let loaded = path.as_deref().map(config::load);
        Self { path, loaded }
    }

    /// The parsed config, when one loaded cleanly.
    pub fn cfg(&self) -> Option<&Config> {
        self.loaded.as_ref().and_then(|r| r.as_ref().ok())
    }

    /// Why no config is available, for callers that report an unresolved local
    /// Agent Client instead of a config-specific row.
    pub(crate) fn load_error(&self) -> Option<String> {
        match &self.loaded {
            Some(Ok(_)) => None,
            Some(Err(error)) => Some(error.to_string()),
            None => Some("未找到配置文件（依次查找 ./cola.toml、~/.cola/cola.toml）".to_string()),
        }
    }

    /// The active Agent Client, resolved leniently: `None` when the config
    /// cannot resolve one (broken table, unknown kind). The report narrows in
    /// that case; it never fails the command.
    pub fn active_client(&self) -> Option<config::ActiveClient> {
        self.cfg()?.active_client().ok()
    }

    /// The active Agent Client's effective OpenCode settings — the same fold
    /// [`Config::resolve_active_client`] applies at boot.
    ///
    /// Deliberately lenient: `None` when the config cannot resolve an active
    /// client (broken table, unknown kind) or the active kind is not OpenCode.
    /// `status`/`doctor` narrow their report in that case rather than failing,
    /// and they must never probe the raw `[opencode]` table when a named
    /// `kind = "opencode"` client is active: its `url`/`generation` are the
    /// ones boot would use (spec #860, ticket #872/#875).
    pub fn effective_opencode(&self) -> Option<config::OpenCodeConfig> {
        self.active_client()?.opencode().cloned()
    }

    /// Whether a config file was found AND parsed.
    pub fn ok(&self) -> bool {
        matches!(self.loaded, Some(Ok(_)))
    }
}

/// Gather the status snapshot. Its absence only narrows what can be reported
/// (claim state, the generation override), never fails the command.
///
/// `client` is the active client built by the composition root (`src/main.rs`,
/// which may name the adapter); the report reads its attachment through the
/// neutral [`ServerLifecycle::attachment_status`] seam, so `cola status` never
/// spells an adapter type (spec #860, ticket #875).
pub async fn gather(state: &ConfigState, log_path: &Path, client: Option<&dyn Backend>) -> Status {
    let cfg = state.cfg();
    let channel = crate::update::current_exe_path()
        .map(|exe| channel_label(crate::update::detect_install_channel(&exe)))
        .unwrap_or("unknown");
    let autostart = AutostartStatus {
        registered: crate::autostart::is_registered(),
        active: crate::autostart::supervisor_is_active(),
        binary: crate::autostart::supervisor_binary_path(),
    };
    let (claimed, host, access_unsupported) = match cfg {
        Some(cfg) => {
            let list = crate::bridge::access::AccessList::load_read_only(&cfg.bridge.access_file);
            match list.unsupported_version() {
                Some(declared) => (None, None, Some(declared.to_string())),
                None => (Some(list.is_claimed()), list.host().map(str::to_string), None),
            }
        }
        None => (None, None, None),
    };
    let server = probe_server(client).await;
    let generation_override = effective_generation_override(state);
    let active_client = gather_client(state, client).await;

    Status {
        version: crate::version::display_version(),
        channel: channel.to_string(),
        running_pid: crate::running_daemon_pid(),
        autostart,
        claimed,
        host,
        access_unsupported,
        config_path: state.path.clone(),
        config_ok: state.ok(),
        log_path: log_path.to_path_buf(),
        generation_override,
        client: active_client,
        server,
    }
}

/// The active client's row, from the config id/kind plus whatever the neutral
/// [`Backend::client_report`] could diagnose. No client built (a broken config,
/// or a kind this build cannot construct) still reports the id and kind the
/// config resolved, with the endpoint as `unknown` — the row is the point.
async fn gather_client(state: &ConfigState, client: Option<&dyn Backend>) -> Option<ClientStatus> {
    let active = state.active_client()?;
    let report = match client {
        Some(client) => client.client_report().await,
        None => None,
    };
    let (endpoint, state_label, detail) = match &report {
        Some(report) => (
            report.endpoint.clone(),
            client_state_label(&report.state).to_string(),
            report.detail.clone(),
        ),
        None => (
            "unknown".to_string(),
            "unknown".to_string(),
            "no report (no client could be built)".to_string(),
        ),
    };
    let capabilities = report
        .as_ref()
        .map(|report| {
            report
                .capabilities
                .iter()
                .map(|capability| ClientCapability {
                    name: capability.name.clone(),
                    value: capability.value.clone(),
                })
                .collect()
        })
        .unwrap_or_default();
    let user_clients = report
        .as_ref()
        .map(|report| report.user_clients.iter().map(client_process).collect())
        .unwrap_or_default();
    Some(ClientStatus {
        id: active.id,
        kind: active.kind.as_str().to_string(),
        endpoint,
        state: state_label,
        detail,
        runtime_binary: report.as_ref().and_then(|report| report.runtime_binary.clone()),
        client_binary: report.as_ref().and_then(|report| report.client_binary.clone()),
        version: report.as_ref().and_then(|report| report.version.clone()),
        platform: report.as_ref().and_then(|report| report.platform.clone()),
        surface_source: report.as_ref().and_then(|report| report.surface_source.clone()),
        capabilities,
        user_clients,
    })
}

fn client_state_label(state: &ClientState) -> &'static str {
    match state {
        ClientState::Attached => "attached",
        ClientState::Unattached => "unattached",
        ClientState::Absent => "absent",
    }
}

fn user_client_state_label(state: UserClientState) -> &'static str {
    match state {
        UserClientState::Attached => "attached",
        UserClientState::Embedded => "embedded",
        UserClientState::Unverified => "unverified",
        UserClientState::Unreachable => "unreachable",
    }
}

fn client_process(client: &UserClient) -> ClientProcess {
    ClientProcess {
        pid: client.pid,
        binary: client.binary.clone(),
        state: user_client_state_label(client.state).to_string(),
        detail: client.detail.clone(),
    }
}

/// Read the client's attachment for the report. `Ok(None)` when there is
/// nothing to report or no client could be built (no config, another kind);
/// `Err` when discovery failed rather than found no server.
pub(crate) async fn probe_server_result(
    client: Option<&dyn Backend>,
) -> Result<Option<ServerStatus>, String> {
    let Some(client) = client else {
        return Ok(None);
    };
    let Some(status) = client
        .attachment_status()
        .await
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    let other_servers = status
        .other_servers
        .into_iter()
        .map(|c| OtherServer {
            url: c.url,
            pid: c.pid,
        })
        .collect();
    Ok(Some(ServerStatus {
        url: status.url,
        pid: status.pid,
        generation: status.generation,
        evidence: status.evidence,
        other_servers,
    }))
}

/// Lenient attachment read for `cola status` and the shared preflight when a
/// discovery failure is expected to narrow the report rather than fail it.
pub(crate) async fn probe_server(client: Option<&dyn Backend>) -> Option<ServerStatus> {
    probe_server_result(client).await.ok().flatten()
}

/// The generation label `cola status` prints (`auto`/`v1`/`v2`) for the
/// **active** Agent Client. A config that cannot resolve one falls back to the
/// raw `[opencode]` table, preserving the old lenient display.
fn effective_generation_override(state: &ConfigState) -> String {
    state
        .effective_opencode()
        .or_else(|| state.cfg().map(|cfg| cfg.opencode.clone()))
        .map(|settings| settings.generation)
        .unwrap_or_default()
        .to_string()
}

/// The human-readable `cola status` report.
pub fn render(s: &Status) -> String {
    let mut out = String::new();
    out.push_str(&format!("{}  ({} 通道)\n", s.version, s.channel));
    out.push_str(&format!("运行: {}\n", running_line(s)));
    out.push_str(&format!("自启动: {}\n", autostart_line(&s.autostart)));
    out.push_str(&format!("认领: {}\n", claimed_line(s)));
    out.push_str(&format!(
        "配置: {}\n",
        match &s.config_path {
            Some(p) if s.config_ok => p.display().to_string(),
            Some(p) => format!("{}（解析失败）", p.display()),
            None => "未找到（见 `cola.toml.example`）".to_string(),
        }
    ));
    out.push_str(&format!("日志: {}\n", s.log_path.display()));
    if let Some(client) = &s.client {
        out.push_str(&format!("客户端: {}\n", client_line(client)));
        if !client.capabilities.is_empty() {
            out.push_str(&format!("能力: {}\n", capability_line(&client.capabilities)));
        }
        if !client.user_clients.is_empty() {
            out.push_str(&format!("本地客户端: {}\n", process_list(&client.user_clients)));
        }
    }
    // The OpenCode row predates the client-scoped rows; keep it exactly as it
    // was for an OpenCode install, and omit it when another client is active
    // (printing "no shared OpenCode server" for a Codex client would be noise).
    if s.client.as_ref().is_none_or(|client| client.kind == "opencode") {
        out.push_str(&format!(
            "OpenCode: {}\n",
            server_line(s.server.as_ref(), &s.generation_override)
        ));
    }
    out
}

/// The client row: id, kind, endpoint and state.
fn client_line(client: &ClientStatus) -> String {
    let state = match client.state.as_str() {
        "attached" => "已连接",
        "unattached" => "未连接",
        "absent" => "未运行",
        _ => "未知",
    };
    format!("{} ({}) → {} [{state}]", client.id, client.kind, client.endpoint)
}

fn capability_line(capabilities: &[ClientCapability]) -> String {
    capabilities
        .iter()
        .map(|capability| format!("{}={}", capability.name, capability.value))
        .collect::<Vec<_>>()
        .join(", ")
}

fn process_list(clients: &[ClientProcess]) -> String {
    clients
        .iter()
        .map(|client| {
            let state = match client.state.as_str() {
                "attached" => "已连接",
                "embedded" => "内嵌服务器",
                "unreachable" => "端点不可达",
                _ => "未验证",
            };
            format!("{} (PID {}, {state})", client.binary, client.pid)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn running_line(s: &Status) -> String {
    match s.running_pid {
        Some(pid) => format!("✅ 运行中 (PID {pid})"),
        None => "✗ 未运行".to_string(),
    }
}

fn autostart_line(a: &AutostartStatus) -> String {
    match a.registered {
        // The query could not answer: say so instead of claiming "not
        // registered" (ADR-0081's fast snapshot must still be honest).
        None => "? 未知（自启动状态查询超时）".to_string(),
        Some(false) => "✗ 未注册".to_string(),
        Some(true) => {
            let state = match a.active {
                Some(true) => "active",
                Some(false) => "inactive",
                // Registered, but the activation query did not answer.
                None => "运行状态未知",
            };
            match &a.binary {
                Some(p) => format!("✅ 已注册 ({state}) → {}", p.display()),
                None => format!("✅ 已注册 ({state})"),
            }
        }
    }
}

fn claimed_line(s: &Status) -> String {
    if let Some(version) = &s.access_unsupported {
        return format!("⚠ 不支持的状态文件版本 {version}（access.json 未读取，且不会写入）");
    }
    match s.claimed {
        Some(true) => match &s.host {
            Some(h) => format!("✅ 机主 = {h}"),
            None => "✅ 已认领".to_string(),
        },
        Some(false) => "✗ 未认领（认领码在启动日志里）".to_string(),
        None => "? 未知（无配置）".to_string(),
    }
}

fn server_line(server: Option<&ServerStatus>, generation_override: &str) -> String {
    match server {
        None => format!("未发现共享服务器（LAZY 启动或 attach-only），覆盖 {generation_override}"),
        Some(s) => {
            let canonical = match &s.generation {
                Some(g) => format!(
                    "{} (PID {}, 世代 {}，覆盖 {})",
                    s.url, s.pid, g, generation_override
                ),
                None => format!(
                    "{} (PID {}, 世代未知：{}；覆盖 {})",
                    s.url, s.pid, s.evidence, generation_override
                ),
            };
            if s.other_servers.is_empty() {
                canonical
            } else {
                format!(
                    "{canonical}\n其他 OpenCode 服务器（未连接）: {}",
                    server_list(&s.other_servers)
                )
            }
        }
    }
}

/// `url (PID n), …` for the servers cola is not attached to.
pub(crate) fn server_list(servers: &[OtherServer]) -> String {
    servers
        .iter()
        .map(|o| format!("{} (PID {})", o.url, o.pid))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The `cola status --json` payload — the same facts, stable keys for scripts.
pub fn render_json(s: &Status) -> serde_json::Value {
    serde_json::json!({
        "version": s.version,
        "channel": s.channel,
        "running": s.running_pid,
        "autostart": {
            "registered": s.autostart.registered,
            "active": s.autostart.active,
            "binary": s.autostart.binary.as_ref().map(|p| p.display().to_string()),
        },
        "claimed": s.claimed,
        "host": s.host,
        "access_unsupported_version": s.access_unsupported,
        "config_path": s.config_path.as_ref().map(|p| p.display().to_string()),
        "config_ok": s.config_ok,
        "log_path": s.log_path.display().to_string(),
        "generation_override": s.generation_override,
        "client": s.client.as_ref().map(|client| serde_json::json!({
            "id": client.id,
            "kind": client.kind,
            "endpoint": client.endpoint,
            "state": client.state,
            "detail": client.detail,
            "runtime_binary": client.runtime_binary,
            "client_binary": client.client_binary,
            "version": client.version,
            "platform": client.platform,
            "surface_source": client.surface_source,
            "capabilities": client.capabilities.iter().map(|capability| serde_json::json!({
                "name": capability.name,
                "value": capability.value,
            })).collect::<Vec<_>>(),
            "user_clients": client.user_clients.iter().map(|user| serde_json::json!({
                "pid": user.pid,
                "binary": user.binary,
                "state": user.state,
                "detail": user.detail,
            })).collect::<Vec<_>>(),
        })),
        "opencode": s.server.as_ref().map(|s| serde_json::json!({
            "url": s.url,
            "pid": s.pid,
            "generation": s.generation,
            "evidence": s.evidence,
            "other_servers": s.other_servers.iter().map(|o| serde_json::json!({
                "url": o.url,
                "pid": o.pid,
            })).collect::<Vec<_>>(),
        })),
    })
}

/// One `cola doctor` check.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Check {
    pub label: String,
    pub status: CheckStatus,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
}

impl Check {
    pub(crate) fn pass(label: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            status: CheckStatus::Pass,
            detail: detail.into(),
        }
    }
    pub(crate) fn warn(label: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            status: CheckStatus::Warn,
            detail: detail.into(),
        }
    }
    pub(crate) fn fail(label: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            status: CheckStatus::Fail,
            detail: detail.into(),
        }
    }
}

/// Whether the report has no failing check (warnings do not fail the run).
pub fn doctor_ok(checks: &[Check]) -> bool {
    !checks.iter().any(|c| c.status == CheckStatus::Fail)
}

/// The human-readable `cola doctor` report, with a summary line.
pub fn render_doctor(checks: &[Check]) -> String {
    let mut out = String::from("cola doctor — 环境检查\n\n");
    for c in checks {
        let mark = match c.status {
            CheckStatus::Pass => "✅",
            CheckStatus::Warn => "⚠️",
            CheckStatus::Fail => "❌",
        };
        out.push_str(&format!("{mark} {}: {}\n", c.label, c.detail));
    }
    let pass = checks.iter().filter(|c| c.status == CheckStatus::Pass).count();
    let warn = checks.iter().filter(|c| c.status == CheckStatus::Warn).count();
    let fail = checks.iter().filter(|c| c.status == CheckStatus::Fail).count();
    out.push_str(&format!(
        "\n{} 项检查，{} 通过，{} 警告，{} 失败\n",
        checks.len(),
        pass,
        warn,
        fail
    ));
    out
}

/// The doctor rows plus the same local Agent Client preflight `cola setup`
/// reports (ADR-0133).
pub struct DoctorReport {
    pub checks: Vec<Check>,
    pub local_agent: crate::preflight::PreflightReport,
}

/// Run `cola doctor`: gather the checks, print the report, and return whether
/// every check passed. `check_turn` is true unless the user passed
/// `--no-turn-check`: it is the one check that writes to the user's runtime,
/// and it runs by default because a provider that cannot complete a turn is
/// exactly the failure a login-shaped check would miss (ADR-0090 decision 3,
/// ticket #883).
fn doctor_json_value(report: &DoctorReport) -> serde_json::Value {
    serde_json::json!({
        "ready": doctor_ok(&report.checks),
        "local_agent": report.local_agent,
        "checks": report.checks,
    })
}

pub async fn run_doctor(
    state: &ConfigState,
    log_path: &Path,
    client: Option<&dyn Backend>,
    check_turn: bool,
    json: bool,
) -> anyhow::Result<bool> {
    let feishu = match state.cfg() {
        Some(cfg) => {
            let client = crate::feishu::client::Client::new(cfg.feishu.clone());
            feishu_checks(&client, &cfg.feishu.app_id).await
        }
        None => vec![Check::fail("飞书凭证", "无配置，无法检查".to_string())],
    };
    let local_agent = crate::preflight::local_preflight(state, client, check_turn, true).await;
    let report = doctor_checks(
        state,
        log_path,
        feishu,
        local_agent,
        crate::codex::computer_use::ComputerUsePlatform::current(),
        crate::codex::discovery::Environment::from_env,
    );
    let ready = doctor_ok(&report.checks);
    if let Some(client) = client {
        crate::backend::lifecycle::detach_within(client, crate::backend::lifecycle::DETACH_BUDGET).await;
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&doctor_json_value(&report))?);
    } else {
        print!("{}", render_doctor(&report.checks));
    }
    Ok(ready)
}

/// Assemble the doctor checks from the resolved config state and gathered I/O.
fn doctor_checks(
    state: &ConfigState,
    log_path: &Path,
    feishu: Vec<Check>,
    local_agent: crate::preflight::PreflightReport,
    platform: crate::codex::computer_use::ComputerUsePlatform,
    environment: impl FnOnce() -> Result<crate::codex::discovery::Environment, crate::codex::error::CodexError>,
) -> DoctorReport {
    let mut checks = Vec::new();

    match (&state.path, &state.loaded) {
        (Some(p), Some(Ok(_))) => checks.push(Check::pass("配置文件", p.display().to_string())),
        (Some(p), Some(Err(e))) => {
            checks.push(Check::fail("配置文件", format!("{} 无法解析：{e}", p.display())))
        }
        _ => checks.push(Check::fail(
            "配置文件",
            "未找到（依次查找 ./cola.toml、~/.cola/cola.toml）".to_string(),
        )),
    }

    checks.extend(feishu);
    checks.extend(local_agent.checks.clone());
    let active = state.active_client();
    checks.extend(codex_doctor_checks(active.as_ref(), platform, environment));

    checks.push(lock_check(crate::lock_state()));
    checks.push(log_check(log_path));

    match crate::autostart::supervisor_binary_path() {
        Some(bin) => match crate::update::current_exe_path() {
            Ok(current) if registered_binary_matches(&bin, &current) => {
                checks.push(Check::pass("自启动二进制", bin.display().to_string()))
            }
            Ok(current) => checks.push(Check::warn(
                "自启动二进制",
                format!(
                    "注册指向 {}，当前为 {}——重新运行 `cola autostart enable`",
                    bin.display(),
                    current.display()
                ),
            )),
            // The registered path exists, but our own binary is not on disk (a
            // replaced/unlinked install): the comparison cannot be made, so
            // report a warning rather than dropping the check.
            Err(_) => checks.push(Check::warn(
                "自启动二进制",
                format!("注册指向 {}，但当前二进制不在磁盘上，无法比较", bin.display()),
            )),
        },
        // A registration exists but its executable could not be read (a
        // malformed unit/plist/Run value): the requested check must still
        // report, as a warning, rather than vanish from the list.
        None if matches!(crate::autostart::is_registered(), Some(true)) => checks.push(Check::warn(
            "自启动二进制",
            "已注册，但无法从注册中解析出可执行路径".to_string(),
        )),
        None => {}
    }

    DoctorReport { checks, local_agent }
}

/// Codex-only doctor rows for the active client; another client never probes
/// the Codex environment.
fn codex_doctor_checks(
    active: Option<&config::ActiveClient>,
    platform: crate::codex::computer_use::ComputerUsePlatform,
    environment: impl FnOnce() -> Result<crate::codex::discovery::Environment, crate::codex::error::CodexError>,
) -> Vec<Check> {
    let Some(codex) = active.filter(|active| active.kind == config::ClientKind::Codex) else {
        return Vec::new();
    };
    match environment() {
        Ok(environment) => codex_diagnostic_checks(Some(codex), Some(&environment), platform),
        Err(error) => codex_environment_error_checks(Some(codex), &error, platform),
    }
}

/// Codex-only diagnostic rows at the doctor seam: runtime MCP path checks and
/// the Computer Use row. Injected environment/platform keep fixtures off the
/// host, and non-Codex clients get no Codex rows at all.
pub(crate) fn codex_diagnostic_checks(
    active: Option<&config::ActiveClient>,
    environment: Option<&crate::codex::discovery::Environment>,
    platform: crate::codex::computer_use::ComputerUsePlatform,
) -> Vec<Check> {
    let Some(active) = active.filter(|active| active.kind == config::ClientKind::Codex) else {
        return Vec::new();
    };
    let Some(environment) = environment else {
        return Vec::new();
    };
    let enabled = active
        .codex()
        .is_some_and(|settings| settings.capabilities.computer_use);
    vec![
        crate::codex::diagnostics::stale_mcp_path_check(&environment.home),
        crate::codex::computer_use::doctor_check_for_platform(enabled, environment, platform),
    ]
}

/// Codex-only Computer Use diagnostic row when the shared Codex environment
/// could not be resolved (for example a relative `CODEX_HOME`). Non-Codex
/// clients get no Codex rows at all.
pub(crate) fn codex_environment_error_checks(
    active: Option<&config::ActiveClient>,
    error: &crate::codex::CodexError,
    platform: crate::codex::computer_use::ComputerUsePlatform,
) -> Vec<Check> {
    let Some(active) = active.filter(|active| active.kind == config::ClientKind::Codex) else {
        return Vec::new();
    };
    let enabled = active
        .codex()
        .is_some_and(|settings| settings.capabilities.computer_use);
    vec![crate::codex::computer_use::doctor_check_for_environment_error(
        enabled,
        &error.to_string(),
        platform,
    )]
}

/// Whether the registered launcher belongs to the same install as the running
/// cola binary. On Windows the launcher is the sibling `cola-companion.exe`,
/// which is intentionally updated less often than `cola.exe` itself.
fn registered_binary_matches(registered: &Path, current: &Path) -> bool {
    if paths_equal(registered, current) {
        return true;
    }
    let companion = registered
        .file_name()
        .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case("cola-companion.exe"));
    companion && paths_equal(&registered.with_file_name("cola.exe"), current)
}

/// Whether two binary paths resolve to the same file (symlinks followed).
fn paths_equal(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// How long a Feishu credential probe or app-state read-back GET may take
/// before `doctor` calls the check a failure. Without this, a service that
/// accepts the connection but never responds would hang the command instead of
/// reporting (ADR-0081).
const FEISHU_CHECK_TIMEOUT: std::time::Duration = READBACK_TIMEOUT;

/// Verify the Feishu credentials by exchanging them for a tenant access token
/// and reading the bot's identity, each bounded by [`FEISHU_CHECK_TIMEOUT`].
/// Never reports the secret. Returns whether the token exchange succeeded so
/// read-back still runs when only the bot identity fails (an app version
/// without `ability.bot` is exactly such a case).
async fn feishu_check(client: &crate::feishu::client::Client, app_id: &str) -> (Check, bool) {
    match tokio::time::timeout(FEISHU_CHECK_TIMEOUT, client.get_access_token()).await {
        Err(_) => (Check::fail("飞书凭证", format!("app {app_id} 认证超时")), false),
        Ok(Err(e)) => (
            Check::fail("飞书凭证", format!("app {app_id} 认证失败：{e}")),
            false,
        ),
        Ok(Ok(_)) => match tokio::time::timeout(FEISHU_CHECK_TIMEOUT, client.bot_open_id()).await {
            Err(_) => (
                Check::fail("飞书凭证", format!("app {app_id} 读取 bot 信息超时")),
                true,
            ),
            Ok(Ok(bot)) => (Check::pass("飞书凭证", format!("app {app_id}，bot {bot}")), true),
            // Both halves are the credential check (ADR-0081): a token that
            // works but a bot identity that does not means the app cannot read
            // its own bot — a failure, not a warning.
            Ok(Err(e)) => (
                Check::fail(
                    "飞书凭证",
                    format!("app {app_id} 可取 token，但读取 bot 信息失败：{e}"),
                ),
                true,
            ),
        },
    }
}

/// Verify Feishu credentials first; only a working token reads back capability
/// state, so a bad secret does not also produce read-back failures. A token
/// that works still reads back app state even when bot info fails, so the
/// console guidance for a missing bot capability is shown.
async fn feishu_checks(client: &crate::feishu::client::Client, app_id: &str) -> Vec<Check> {
    let (credential, token_ok) = feishu_check(client, app_id).await;
    let mut checks = vec![credential];
    if token_ok {
        checks.extend(feishu_app_checks(client, app_id).await);
    }
    checks
}

/// Read-only capability checks against the tenant app-state APIs.
async fn feishu_app_checks(client: &crate::feishu::client::Client, app_id: &str) -> Vec<Check> {
    let app = match client.app_info(app_id).await {
        Ok(app) => app,
        Err(error) => return feishu_read_error_checks(error, app_id, "应用信息"),
    };
    let mut checks = Vec::new();
    let grants = match client.tenant_scope_grants().await {
        Ok(grants) => Some(grants),
        Err(error) => {
            checks.extend(feishu_read_error_checks(error, app_id, "租户授权状态"));
            None
        }
    };
    let mut version_read_failed = false;
    let online_version = match read_app_version(client, app_id, app.online_version_id.as_deref()).await {
        Ok(version) => version,
        Err(error) => {
            version_read_failed = true;
            checks.extend(feishu_read_error_checks(error, app_id, "应用版本信息"));
            None
        }
    };
    let unaudit_version =
        if app.unaudit_version_id.is_some() && app.unaudit_version_id == app.online_version_id {
            online_version.clone()
        } else {
            match read_app_version(client, app_id, app.unaudit_version_id.as_deref()).await {
                Ok(version) => version,
                Err(error) => {
                    version_read_failed = true;
                    checks.extend(feishu_read_error_checks(error, app_id, "应用版本信息"));
                    None
                }
            }
        };
    let review = review_state(&app, online_version.as_ref(), unaudit_version.as_ref());
    let active_version = online_version.as_ref().or(unaudit_version.as_ref());
    checks.push(feishu_scope_check(&app, grants.as_deref(), &review, app_id));
    checks.push(feishu_event_check(active_version, version_read_failed));
    checks.push(feishu_bot_capability_check(
        active_version,
        version_read_failed,
        app_id,
    ));
    checks.push(feishu_callback_check(&app));
    checks.push(feishu_publish_check(&app, online_version.as_ref(), &review));
    checks.push(feishu_approval_check(&review));
    checks
}

async fn read_app_version(
    client: &crate::feishu::client::Client,
    app_id: &str,
    version_id: Option<&str>,
) -> Result<Option<AppVersionInfo>, ApiReadError> {
    let Some(version_id) = version_id else {
        return Ok(None);
    };
    client.app_version_info(app_id, version_id).await.map(Some)
}

fn feishu_read_error_checks(error: ApiReadError, app_id: &str, what: &str) -> Vec<Check> {
    match error {
        ApiReadError::MissingSelfManage { code, .. } => vec![Check::fail(
            "飞书应用自检权限",
            format!(
                "缺少 `{}`（code={code}），无法读取{what}——运行 `cola setup` 补全权限",
                manifest::SELF_MANAGE_SCOPE
            ),
        )],
        ApiReadError::AppUnavailable { code, .. } => vec![Check::fail(
            "飞书应用安装状态",
            format!(
                "应用 {app_id} 未安装或当前租户不可见（code={code}），无法读取{what}——运行 `cola setup` 重新绑定应用"
            ),
        )],
        ApiReadError::Timeout(_) => vec![Check::fail(
            "飞书应用读取超时",
            format!(
                "读取{what}超时（{} 秒）——检查网络或代理后重试",
                READBACK_TIMEOUT.as_secs()
            ),
        )],
        other => vec![Check::fail(
            "飞书应用读取",
            format!("读取{what}失败：{other}——运行 `cola setup` 检查应用配置"),
        )],
    }
}

fn scope_missing_reason(app: &AppInfo, grants: &[ScopeGrant], scope: &str) -> Option<&'static str> {
    let configured = app.scopes.iter().any(|candidate| candidate.as_str() == scope);
    let granted = grants
        .iter()
        .any(|grant| grant.scope_name.as_str() == scope && grant.grant_status == 1);
    match (configured, granted) {
        (true, true) => None,
        (false, false) => Some("未配置且未授权"),
        (false, true) => Some("未配置"),
        (true, false) => Some("未授权"),
    }
}

fn feishu_scope_check(
    app: &AppInfo,
    grants: Option<&[ScopeGrant]>,
    review: &ReviewState,
    app_id: &str,
) -> Check {
    let Some(grants) = grants else {
        return feishu_scope_config_only_check(app, app_id);
    };
    let pending = matches!(review, ReviewState::Pending { .. });
    let mut missing_required = Vec::new();
    let mut pending_required = Vec::new();
    let mut missing_optional: Vec<(&'static str, &'static str)> = Vec::new();
    for scope in manifest::SCOPES {
        let Some(reason) = scope_missing_reason(app, grants, scope.name) else {
            continue;
        };
        let entry = format!("`{}`（{reason}）", scope.name);
        if scope.optional {
            missing_optional.push((scope.name, reason));
        } else if pending && reason == "未授权" {
            pending_required.push(entry);
        } else {
            missing_required.push(entry);
        }
    }
    let console = manifest::console_app_url(app_id);
    if !missing_required.is_empty() {
        let mut detail = format!(
            "缺少必需权限：{}——运行 `cola setup` 补全（控制台：{console}）",
            missing_required.join("、")
        );
        if !pending_required.is_empty() {
            detail.push_str(&format!("；必需权限待审批：{}", pending_required.join("、")));
        }
        return Check::fail("飞书应用权限", detail);
    }
    if !pending_required.is_empty() {
        let mut detail = format!(
            "必需权限待审批：{}——企业管理员通过后生效（控制台：{console}）",
            pending_required.join("、")
        );
        if !missing_optional.is_empty() {
            detail.push_str(&format!(
                "；可选权限未授予：{}（不影响其余功能）——{}",
                format_optional_scopes(&missing_optional),
                optional_scope_advice(app_id, &missing_optional, pending)
            ));
        }
        return Check::warn("飞书应用权限", detail);
    }
    if !missing_optional.is_empty() {
        return Check::warn(
            "飞书应用权限",
            format!(
                "可选权限未授予：{}（不影响其余功能）——{}",
                format_optional_scopes(&missing_optional),
                optional_scope_advice(app_id, &missing_optional, pending)
            ),
        );
    }
    Check::pass(
        "飞书应用权限",
        format!("必需权限 {} 项齐全", manifest::required_scopes().count()),
    )
}

fn format_optional_scopes(missing: &[(&'static str, &'static str)]) -> String {
    missing
        .iter()
        .map(|(name, reason)| format!("`{name}`（{reason}）"))
        .collect::<Vec<_>>()
        .join("、")
}

fn optional_scope_advice(app_id: &str, missing: &[(&'static str, &'static str)], pending: bool) -> String {
    let console = manifest::console_app_url(app_id);
    if missing.iter().any(|(_, reason)| *reason != "未授权") {
        if pending {
            format!(
                "待审批通过后可运行 `cola setup --include-optional` 补全，或在飞书开发者后台添加/授权（{console}）"
            )
        } else {
            format!("可运行 `cola setup --include-optional` 补全，或在飞书开发者后台添加/授权（{console}）")
        }
    } else {
        format!("请在飞书开发者后台完成租户授权（{console}）")
    }
}

fn feishu_scope_config_only_check(app: &AppInfo, app_id: &str) -> Check {
    let missing_required: Vec<String> = manifest::SCOPES
        .iter()
        .filter(|scope| !scope.optional)
        .filter(|scope| {
            !app.scopes
                .iter()
                .any(|configured| configured.as_str() == scope.name)
        })
        .map(|scope| format!("`{}`（未配置）", scope.name))
        .collect();
    if !missing_required.is_empty() {
        return Check::fail(
            "飞书应用权限",
            format!(
                "缺少必需权限（未配置）：{}——运行 `cola setup` 补全（控制台：{}）",
                missing_required.join("、"),
                manifest::console_app_url(app_id)
            ),
        );
    }
    Check::warn(
        "飞书应用权限",
        format!(
            "必需权限 {} 项已配置；租户授权状态未知，无法确认授权结果",
            manifest::required_scopes().count()
        ),
    )
}

fn quote_names(names: &[&str]) -> String {
    names
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join("、")
}

fn feishu_event_check(version: Option<&AppVersionInfo>, version_read_failed: bool) -> Check {
    let Some(version) = version else {
        if version_read_failed {
            return Check::warn("飞书事件订阅", "应用版本信息读取失败，事件订阅状态未知");
        }
        return Check::fail(
            "飞书事件订阅",
            "未找到应用版本，无法读取事件订阅——运行 `cola setup` 补全并发布应用",
        );
    };
    let missing: Vec<&str> = manifest::EVENTS
        .iter()
        .copied()
        .filter(|wanted| !version.events.iter().any(|actual| actual == wanted))
        .collect();
    if missing.is_empty() {
        Check::pass("飞书事件订阅", format!("已订阅 {}", manifest::EVENTS.join("、")))
    } else {
        Check::fail(
            "飞书事件订阅",
            format!("缺少事件订阅：{}——运行 `cola setup` 补全", quote_names(&missing)),
        )
    }
}

fn feishu_bot_capability_check(
    version: Option<&AppVersionInfo>,
    version_read_failed: bool,
    app_id: &str,
) -> Check {
    let Some(version) = version else {
        if version_read_failed {
            return Check::warn("飞书机器人能力", "应用版本信息读取失败，机器人能力状态未知");
        }
        return Check::fail(
            "飞书机器人能力",
            format!(
                "未找到应用版本，无法确认机器人能力——运行 `cola setup` 补全并发布应用（控制台：{}）",
                manifest::console_app_url(app_id)
            ),
        );
    };
    if version.bot_capability {
        Check::pass("飞书机器人能力", "已开启机器人能力")
    } else {
        Check::fail(
            "飞书机器人能力",
            format!(
                "应用版本未开启机器人能力（ability.bot 缺失）——请在飞书开发者后台开启「机器人」能力后重新发布（控制台：{}）",
                manifest::console_app_url(app_id)
            ),
        )
    }
}

fn feishu_callback_check(app: &AppInfo) -> Check {
    let missing: Vec<&str> = manifest::CALLBACKS
        .iter()
        .copied()
        .filter(|wanted| !app.callbacks.iter().any(|actual| actual == wanted))
        .collect();
    if missing.is_empty() {
        Check::pass(
            "飞书卡片回调",
            format!("已订阅 {}", manifest::CALLBACKS.join("、")),
        )
    } else {
        Check::fail(
            "飞书卡片回调",
            format!("缺少卡片回调：{}——运行 `cola setup` 补全", quote_names(&missing)),
        )
    }
}

enum ReviewState {
    None,
    Pending { version_id: String },
    Rejected { version_id: String },
}

fn review_state(
    app: &AppInfo,
    online_version: Option<&AppVersionInfo>,
    unaudit_version: Option<&AppVersionInfo>,
) -> ReviewState {
    if let Some(version_id) = &app.unaudit_version_id {
        let rejected = unaudit_version.is_some_and(|info| info.status == 2);
        return if rejected {
            ReviewState::Rejected {
                version_id: version_id.clone(),
            }
        } else {
            ReviewState::Pending {
                version_id: version_id.clone(),
            }
        };
    }
    if let Some(info) = online_version {
        let version_id = app.online_version_id.clone().unwrap_or_else(|| "?".to_string());
        if info.status == 2 {
            return ReviewState::Rejected { version_id };
        }
        if info.status == 3 {
            return ReviewState::Pending { version_id };
        }
    }
    ReviewState::None
}

fn feishu_publish_check(
    app: &AppInfo,
    online_version: Option<&AppVersionInfo>,
    review: &ReviewState,
) -> Check {
    if app.online_version_id.is_some() && online_version.is_none() {
        let version_id = app.online_version_id.as_deref().unwrap_or("?");
        return Check::warn(
            "飞书应用发布",
            format!("online 版本 {version_id} 状态未知（版本信息读取失败）——无法确认是否已发布"),
        );
    }
    let published = app.online_version_id.is_some() && online_version.is_some_and(|info| info.status == 1);
    if published {
        let version_id = app.online_version_id.as_deref().unwrap_or("?");
        return Check::pass("飞书应用发布", format!("已发布（online 版本 {version_id}）"));
    }
    match review {
        ReviewState::Rejected { version_id } => Check::fail(
            "飞书应用发布",
            format!(
                "应用版本 {version_id} 审核被拒绝（status=2）——请在开发者后台修改后重新提交，或运行 `cola setup`"
            ),
        ),
        ReviewState::Pending { version_id } => Check::warn(
            "飞书应用发布",
            format!("尚无已发布版本（待审批，版本 {version_id}）——企业管理员通过后生效"),
        ),
        ReviewState::None => Check::fail(
            "飞书应用发布",
            "应用未发布（online_version_id 为空或版本 status != 1）——运行 `cola setup` 补全并发布",
        ),
    }
}

fn feishu_approval_check(review: &ReviewState) -> Check {
    match review {
        ReviewState::Rejected { version_id } => Check::fail(
            "飞书应用审批",
            format!(
                "版本 {version_id} 审核被拒绝（status=2）——请在开发者后台修改后重新提交，或运行 `cola setup`"
            ),
        ),
        ReviewState::Pending { version_id } => Check::warn(
            "飞书应用审批",
            format!("待审批（版本 {version_id}）——企业管理员通过后生效"),
        ),
        ReviewState::None => Check::pass("飞书应用审批", "无待审批版本"),
    }
}

/// Report the log file's state: present (with size), not yet created in an
/// existing directory, or in a directory that does not exist yet (created on
/// the next start).
fn log_check(path: &Path) -> Check {
    match std::fs::metadata(path) {
        // A directory at the log path can never be opened for appending — the
        // daemon would fail to start logging. A misconfigured `--log-file` is a
        // failure, not a pass.
        Ok(m) if m.is_dir() => Check::fail(
            "日志文件",
            format!("{} 是目录，无法作为日志文件写入", path.display()),
        ),
        Ok(m) => Check::pass("日志文件", format!("{}（{} 字节）", path.display(), m.len())),
        Err(_) if path.parent().is_some_and(Path::exists) => {
            Check::pass("日志文件", format!("{}（尚未创建）", path.display()))
        }
        Err(_) => Check::warn(
            "日志文件",
            format!("{} 所在目录不存在（启动时会创建）", path.display()),
        ),
    }
}

/// Report the Singleton Lock state (ADR-0081). A live cola holder is healthy;
/// a stale or foreign lock is a WARNING, not a silent pass — a stale file means
/// the last instance died uncleanly (the next start reclaims it), and a
/// non-cola owner is the PID-reuse hazard the takeover guards against.
fn lock_check(state: crate::LockState) -> Check {
    match state {
        crate::LockState::Absent => Check::pass("单例锁", "无运行实例".to_string()),
        crate::LockState::Held(pid) => Check::pass("单例锁", format!("由 PID {pid} 持有")),
        crate::LockState::Stale(pid) => {
            Check::warn("单例锁", format!("陈旧锁（PID {pid} 已不存在），下次启动会回收"))
        }
        crate::LockState::Foreign(pid) => {
            Check::warn("单例锁", format!("锁文件指向的 PID {pid} 不是 cola 进程"))
        }
        // The file exists but is unusable: a failure, because a start would have
        // to reclaim it and an operator must know the lock is corrupt.
        crate::LockState::Malformed => Check::fail(
            "单例锁",
            "锁文件内容无法解析（不是 PID）；启动会拒绝并要求手动删除该文件".to_string(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::lifecycle::{ClientReport, TurnProbe};
    use crate::codex::diagnostics::stale_mcp_path_check;
    use crate::codex::preconditions::{Breakaway, Elevation, Preconditions, SocketBudget};
    use crate::preflight::{
        OPENCODE_BIN_NAMES, SearchPath, binary_check_for, codex_checks, codex_client_checks,
        codex_preconditions, multiple_servers_check, unverified_proof_hint, which_opencode_in,
        windows_precondition_checks,
    };

    /// `cola status` still reports URL, pid, generation and the other servers
    /// for an OpenCode attachment — read through the neutral lifecycle seam, so
    /// this module never names the adapter (spec #860, ticket #875).
    #[tokio::test]
    async fn probe_reads_the_attachment_through_the_client_seam() {
        let mut mock = crate::bridge::test_support::MockBackend::new(Vec::new());
        mock.attachment = Some(crate::backend::lifecycle::AttachmentStatus {
            url: "http://localhost:49374".into(),
            pid: 42,
            generation: Some("v2".into()),
            evidence: String::new(),
            other_servers: vec![crate::backend::lifecycle::OtherServer {
                url: "http://localhost:4096".into(),
                pid: 7,
            }],
        });

        let server = probe_server(Some(&mock)).await.expect("the attachment reports");

        assert_eq!(server.url, "http://localhost:49374");
        assert_eq!(server.pid, 42);
        assert_eq!(server.generation.as_deref(), Some("v2"));
        assert_eq!(
            server.other_servers,
            vec![OtherServer {
                url: "http://localhost:4096".into(),
                pid: 7,
            }]
        );
    }

    fn sample_status() -> Status {
        Status {
            version: "cola 0.13.1-dev main@abc1234".into(),
            channel: "github".into(),
            running_pid: Some(4321),
            autostart: AutostartStatus {
                registered: Some(true),
                active: Some(true),
                binary: Some(PathBuf::from("/usr/local/bin/cola")),
            },
            claimed: Some(true),
            host: Some("ou_abc".into()),
            access_unsupported: None,
            config_path: Some(PathBuf::from("/home/u/cola.toml")),
            config_ok: true,
            log_path: PathBuf::from("/home/u/.cola/cola.log"),
            generation_override: "auto".into(),
            client: Some(ClientStatus {
                id: "default".into(),
                kind: "opencode".into(),
                endpoint: "http://localhost:4096".into(),
                state: "attached".into(),
                detail: "attached (generation v2)".into(),
                runtime_binary: None,
                client_binary: None,
                version: None,
                platform: None,
                surface_source: None,
                capabilities: vec![ClientCapability {
                    name: "generation".into(),
                    value: "v2".into(),
                }],
                user_clients: Vec::new(),
            }),
            server: Some(ServerStatus {
                url: "http://localhost:4096".into(),
                pid: 99,
                generation: Some("v2".into()),
                evidence: String::new(),
                other_servers: Vec::new(),
            }),
        }
    }

    #[test]
    fn render_reports_every_fact() {
        let text = render(&sample_status());
        assert!(text.contains("cola 0.13.1-dev main@abc1234"));
        assert!(text.contains("github 通道"));
        assert!(text.contains("✅ 运行中 (PID 4321)"));
        assert!(text.contains("✅ 已注册 (active) → /usr/local/bin/cola"));
        assert!(text.contains("✅ 机主 = ou_abc"));
        assert!(text.contains("/home/u/cola.toml"));
        assert!(text.contains("/home/u/.cola/cola.log"));
        assert!(text.contains("http://localhost:4096 (PID 99, 世代 v2，覆盖 auto)"));
    }

    #[test]
    fn render_handles_absent_facts() {
        let s = Status {
            running_pid: None,
            autostart: AutostartStatus {
                registered: Some(false),
                active: Some(false),
                binary: None,
            },
            claimed: Some(false),
            host: None,
            config_path: None,
            config_ok: false,
            server: None,
            ..sample_status()
        };
        let text = render(&s);
        assert!(text.contains("✗ 未运行"));
        assert!(text.contains("✗ 未注册"));
        assert!(text.contains("✗ 未认领"));
        assert!(text.contains("未找到"));
        assert!(text.contains("未发现共享服务器"));
    }

    /// A registration query that timed out must read as unknown, not as
    /// "not registered" (#716's acceptance; a Windows `reg query` timeout).
    #[test]
    fn an_unanswered_autostart_query_reads_as_unknown() {
        let s = Status {
            autostart: AutostartStatus {
                registered: None,
                active: Some(false),
                binary: None,
            },
            ..sample_status()
        };
        let text = render(&s);
        assert!(text.contains("未知"), "{}", text);
        assert!(!text.contains("✗ 未注册"), "{}", text);
        assert!(render_json(&s)["autostart"]["registered"].is_null());
    }

    /// A registration whose activation query timed out must read as unknown,
    /// not as "inactive" (#716's acceptance; `systemctl --user is-active`).
    #[test]
    fn an_unanswered_activation_query_reads_as_unknown() {
        let s = Status {
            autostart: AutostartStatus {
                registered: Some(true),
                active: None,
                binary: None,
            },
            ..sample_status()
        };
        let text = render(&s);
        assert!(text.contains("运行状态未知"), "{}", text);
        assert!(!text.contains("inactive"), "{}", text);
        assert!(render_json(&s)["autostart"]["active"].is_null());
    }

    #[tokio::test]
    async fn gather_surfaces_an_unsupported_access_file() {
        let dir = tempfile::tempdir().unwrap();
        let access_path = dir.path().join("access.json");
        std::fs::write(&access_path, r#"{"version":3,"host":"ou_host"}"#).unwrap();
        let config_path = dir.path().join("cola.toml");
        std::fs::write(
            &config_path,
            format!(
                "[feishu]\napp_id = \"a\"\napp_secret = \"b\"\n\n[bridge]\naccess_file = \"{}\"\n",
                access_path.display().to_string().replace('\\', "/")
            ),
        )
        .unwrap();
        let state = ConfigState::from_env(config_path.to_str());
        let status = gather(&state, &dir.path().join("cola.log"), None).await;
        assert_eq!(status.access_unsupported.as_deref(), Some("3"));
        assert_eq!(status.claimed, None, "not silently unclaimed");
        assert_eq!(status.host, None);
    }

    #[test]
    fn render_surfaces_an_unsupported_access_file() {
        let s = Status {
            claimed: None,
            host: None,
            access_unsupported: Some("3".into()),
            ..sample_status()
        };
        let text = render(&s);
        assert!(
            text.contains("不支持的状态文件版本 3"),
            "the report names the unsupported version: {text}"
        );
        assert!(!text.contains("✗ 未认领"), "not silently unclaimed: {text}");
        let v = render_json(&s);
        assert_eq!(v["access_unsupported_version"], "3");
        assert!(v["claimed"].is_null());
    }

    #[test]
    fn render_shows_a_broken_config_path() {
        let s = Status {
            config_path: Some(PathBuf::from("/bad/cola.toml")),
            config_ok: false,
            ..sample_status()
        };
        assert!(render(&s).contains("/bad/cola.toml（解析失败）"));
    }

    #[test]
    fn render_reports_an_inconclusive_generation_with_evidence() {
        let s = Status {
            server: Some(ServerStatus {
                url: "http://localhost:49374".into(),
                pid: 7,
                generation: None,
                evidence: "GET /api/info -> 503 (migrating)".into(),
                other_servers: Vec::new(),
            }),
            ..sample_status()
        };
        let text = render(&s);
        assert!(text.contains("世代未知"));
        assert!(text.contains("503"));
    }

    #[test]
    fn render_json_carries_the_same_facts() {
        let v = render_json(&sample_status());
        assert_eq!(v["running"], 4321);
        assert_eq!(v["autostart"]["registered"], true);
        assert_eq!(v["autostart"]["binary"], "/usr/local/bin/cola");
        assert_eq!(v["claimed"], true);
        assert_eq!(v["generation_override"], "auto");
        assert_eq!(v["opencode"]["generation"], "v2");
        assert_eq!(v["opencode"]["pid"], 99);
    }

    #[test]
    fn render_json_nulls_absent_facts() {
        let v = render_json(&Status {
            running_pid: None,
            claimed: None,
            host: None,
            config_path: None,
            server: None,
            ..sample_status()
        });
        assert!(v["running"].is_null());
        assert!(v["claimed"].is_null());
        assert!(v["config_path"].is_null());
        assert!(v["opencode"].is_null());
        // The override is still readable with no server running.
        assert_eq!(v["generation_override"], "auto");
    }

    #[test]
    fn render_lists_other_default_store_servers() {
        let s = Status {
            server: Some(ServerStatus {
                url: "http://localhost:49374".into(),
                pid: 7,
                generation: Some("v2".into()),
                evidence: String::new(),
                other_servers: vec![OtherServer {
                    url: "http://localhost:4096".into(),
                    pid: 9,
                }],
            }),
            ..sample_status()
        };
        let text = render(&s);
        assert!(text.contains("http://localhost:49374 (PID 7, 世代 v2"));
        assert!(text.contains("其他 OpenCode 服务器（未连接）"));
        assert!(text.contains("http://localhost:4096 (PID 9)"));
    }

    #[test]
    fn render_json_carries_other_servers() {
        let s = Status {
            server: Some(ServerStatus {
                url: "http://localhost:49374".into(),
                pid: 7,
                generation: Some("v2".into()),
                evidence: String::new(),
                other_servers: vec![OtherServer {
                    url: "http://localhost:4096".into(),
                    pid: 9,
                }],
            }),
            ..sample_status()
        };
        let v = render_json(&s);
        assert_eq!(v["opencode"]["other_servers"][0]["url"], "http://localhost:4096");
        assert_eq!(v["opencode"]["other_servers"][0]["pid"], 9);
        // One server is still the normal case: an empty list, not a missing key.
        let one = render_json(&sample_status());
        assert_eq!(one["opencode"]["other_servers"], serde_json::json!([]));
    }

    /// The client-scoped rows (ticket #883) name the active client, its
    /// endpoint and the capabilities the connection advertised.
    fn codex_client_status() -> ClientStatus {
        ClientStatus {
            id: "ada".into(),
            kind: "codex".into(),
            endpoint: "unix:///home/u/.codex/app-server-control/app-server-control.sock".into(),
            state: "attached".into(),
            detail: "attached to the app-server daemon (version 0.166.0, unix/linux)".into(),
            runtime_binary: Some("/home/u/.codex/packages/app-server-daemon/current/bin/codex".into()),
            client_binary: Some("/usr/local/bin/codex".into()),
            version: Some("0.166.0".into()),
            platform: Some("unix/linux".into()),
            surface_source: Some("pinned 0.166.0".into()),
            capabilities: vec![
                ClientCapability {
                    name: "background_tasks".into(),
                    value: "unsupported".into(),
                },
                ClientCapability {
                    name: "surface".into(),
                    value: "pinned 0.166.0".into(),
                },
            ],
            user_clients: vec![ClientProcess {
                pid: 77,
                binary: "codex".into(),
                state: "attached".into(),
                detail: "shares the daemon".into(),
            }],
        }
    }

    /// A full `ClientReport` for the doctor checks, with one local client.
    fn codex_report(state: ClientState, user_clients: Vec<UserClient>) -> ClientReport {
        ClientReport {
            endpoint: "unix:///tmp/codex-home/app-server-control/app-server-control.sock".into(),
            state,
            detail: "daemon at /tmp/codex-home/app-server-control/app-server-control.sock".into(),
            runtime_binary: Some("/managed/bin/codex".into()),
            version: Some("0.166.0".into()),
            platform: Some("unix/linux".into()),
            surface_source: Some("pinned 0.166.0".into()),
            capabilities: Vec::new(),
            user_clients,
            client_binary: Some("/usr/bin/codex".into()),
        }
    }

    fn attached_user(pid: i32) -> UserClient {
        UserClient {
            pid,
            binary: "codex".into(),
            state: UserClientState::Attached,
            detail: "shares the daemon through unix:///tmp/codex-home/app-server-control.sock".into(),
        }
    }

    #[test]
    fn render_reports_the_active_client_and_its_capabilities() {
        let s = Status {
            client: Some(codex_client_status()),
            server: None,
            ..sample_status()
        };
        let text = render(&s);
        assert!(
            text.contains(
                "客户端: ada (codex) → unix:///home/u/.codex/app-server-control/app-server-control.sock [已连接]"
            ),
            "{text}"
        );
        assert!(text.contains("能力: background_tasks=unsupported"), "{text}");
        assert!(text.contains("本地客户端: codex (PID 77, 已连接)"), "{text}");
        assert!(
            !text.contains("OpenCode:"),
            "a Codex client does not print the OpenCode row: {text}"
        );
    }

    /// The OpenCode rows stay exactly as they were: the client row is additive.
    #[test]
    fn render_keeps_the_opencode_row_for_an_opencode_client() {
        let text = render(&sample_status());
        assert!(text.contains("客户端: default (opencode)"), "{text}");
        assert!(text.contains("OpenCode: http://localhost:4096"), "{text}");
    }

    #[test]
    fn render_json_names_the_active_client_kind_endpoint_and_capabilities() {
        let s = Status {
            client: Some(codex_client_status()),
            server: None,
            ..sample_status()
        };
        let v = render_json(&s);
        assert_eq!(v["client"]["id"], "ada");
        assert_eq!(v["client"]["kind"], "codex");
        assert_eq!(
            v["client"]["endpoint"],
            "unix:///home/u/.codex/app-server-control/app-server-control.sock"
        );
        assert_eq!(v["client"]["state"], "attached");
        assert_eq!(v["client"]["version"], "0.166.0");
        assert_eq!(v["client"]["surface_source"], "pinned 0.166.0");
        assert_eq!(v["client"]["capabilities"][0]["name"], "background_tasks");
        assert_eq!(v["client"]["capabilities"][0]["value"], "unsupported");
        assert_eq!(v["client"]["user_clients"][0]["state"], "attached");
        assert!(v["opencode"].is_null(), "the absent OpenCode row is intact");
    }

    #[tokio::test]
    async fn gather_names_the_active_client_without_a_probe() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cola.toml");
        std::fs::write(
            &path,
            r#"
[feishu]
app_id = "a"
app_secret = "b"

[bridge]
default_client = "ada"

[clients.ada]
kind = "codex"
"#,
        )
        .unwrap();
        let state = ConfigState::from_env(path.to_str());
        let status = gather(&state, &dir.path().join("cola.log"), None).await;
        let client = status
            .client
            .as_ref()
            .expect("the config's active client is named");
        assert_eq!(client.id, "ada");
        assert_eq!(client.kind, "codex");
        assert_eq!(client.endpoint, "unknown");
        assert_eq!(client.state, "unknown");
        let v = render_json(&status);
        assert_eq!(v["client"]["id"], "ada");
        assert_eq!(v["client"]["kind"], "codex");
    }

    #[tokio::test]
    async fn gather_reads_the_client_report_through_the_seam() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cola.toml");
        std::fs::write(
            &path,
            r#"
[feishu]
app_id = "a"
app_secret = "b"

[bridge]
default_client = "ada"

[clients.ada]
kind = "codex"
"#,
        )
        .unwrap();
        let state = ConfigState::from_env(path.to_str());
        let mut mock = crate::bridge::test_support::MockBackend::new(Vec::new());
        mock.client_report = Some(codex_report(ClientState::Attached, vec![attached_user(77)]));
        let status = gather(&state, &dir.path().join("cola.log"), Some(&mock)).await;
        let client = status.client.expect("the seam's report is used");
        assert_eq!(client.id, "ada");
        assert_eq!(client.kind, "codex");
        assert_eq!(
            client.endpoint,
            "unix:///tmp/codex-home/app-server-control/app-server-control.sock"
        );
        assert_eq!(client.state, "attached");
        assert_eq!(client.version.as_deref(), Some("0.166.0"));
        assert_eq!(client.user_clients[0].state, "attached");
    }

    /// A proven embedded client is a named FAIL (ADR-0090 decision 3): the
    /// user's TUI shares nothing, so cola would silently mirror nothing.
    #[test]
    fn an_embedded_codex_client_fails_doctor() {
        let report = codex_report(
            ClientState::Attached,
            vec![UserClient {
                pid: 9,
                binary: "codex".into(),
                state: UserClientState::Embedded,
                detail: "runs with `--no-daemon`, so its app-server is in-process".into(),
            }],
        );
        let checks = codex_client_checks(
            Some(&report),
            Some(&TurnProbe::Passed {
                detail: "ok".into(),
                cleanup: None,
            }),
            config::ServerStartPolicy::Auto,
            true,
            true,
        );
        assert!(!doctor_ok(&checks), "{checks:?}");
        let local = checks
            .iter()
            .find(|check| check.label == "Codex 本地客户端")
            .expect("the local-client check");
        assert_eq!(local.status, CheckStatus::Fail);
        assert!(local.detail.contains("in-process"), "{}", local.detail);
        assert!(local.detail.contains("--remote"), "{}", local.detail);
    }

    /// Linux acceptance (#1447): an embedded client is still diagnosed with the
    /// attach remedy when no shared daemon is running at all.
    #[test]
    fn an_embedded_codex_client_fails_doctor_even_when_the_daemon_is_absent() {
        let report = codex_report(
            ClientState::Absent,
            vec![UserClient {
                pid: 9,
                binary: "codex".into(),
                state: UserClientState::Embedded,
                detail: "no daemon is running, so the TUI fell back to an embedded app-server".into(),
            }],
        );
        let checks = codex_client_checks(
            Some(&report),
            None,
            config::ServerStartPolicy::Never,
            false,
            false,
        );
        let local = checks
            .iter()
            .find(|check| check.label == "Codex 本地客户端")
            .expect("the local-client check");
        assert_eq!(local.status, CheckStatus::Fail);
        assert!(
            local.detail.contains("codex app-server daemon start"),
            "{}",
            local.detail
        );
        assert!(local.detail.contains("--remote"), "{}", local.detail);
    }

    /// An unverified sharing state is never a pass: it says exactly what the
    /// process table could not establish.
    #[test]
    fn an_unverified_codex_client_is_a_warning() {
        let report = codex_report(
            ClientState::Attached,
            vec![UserClient {
                pid: 9,
                binary: "codex".into(),
                state: UserClientState::Unverified,
                detail: "names no daemon".into(),
            }],
        );
        let checks = codex_client_checks(
            Some(&report),
            Some(&TurnProbe::Passed {
                detail: "ok".into(),
                cleanup: None,
            }),
            config::ServerStartPolicy::Auto,
            true,
            true,
        );
        let local = checks
            .iter()
            .find(|check| check.label == "Codex 本地客户端")
            .expect("the local-client check");
        assert_eq!(local.status, CheckStatus::Warn);
        assert!(
            local.detail.contains("无法证明它已连接到共享 app-server daemon"),
            "{}",
            local.detail
        );
    }

    /// A detail without the platform's own proof text still gets the platform
    /// hint: the suppression above is conditional, not unconditional.
    #[test]
    fn a_detail_without_the_platform_evidence_keeps_the_hint() {
        let report = codex_report(
            ClientState::Attached,
            vec![UserClient {
                pid: 9,
                binary: "codex".into(),
                state: UserClientState::Unverified,
                detail: "names no `--remote`; argv cannot establish a live connection".into(),
            }],
        );
        let checks = codex_client_checks(
            Some(&report),
            Some(&TurnProbe::Passed {
                detail: "ok".into(),
                cleanup: None,
            }),
            config::ServerStartPolicy::Auto,
            true,
            true,
        );
        let local = checks
            .iter()
            .find(|check| check.label == "Codex 本地客户端")
            .expect("the local-client check");
        assert_eq!(local.status, CheckStatus::Warn);
        assert!(
            local.detail.contains(unverified_proof_hint(std::env::consts::OS)),
            "the platform hint is missing: {}",
            local.detail
        );
    }

    /// The Windows hint names only the evidence Windows has — process identity
    /// and `--remote` argv — and never claims the connection works. The client
    /// is unverified, so a working connection is the one fact cola cannot
    /// assert (ticket #954 review).
    #[test]
    fn the_windows_unverified_hint_claims_only_identity_and_argv() {
        let hint = unverified_proof_hint("windows");
        assert!(hint.contains("进程身份"), "{hint}");
        assert!(hint.contains("`--remote` argv"), "{hint}");
        assert!(hint.contains("没有套接字描述符"), "{hint}");
        assert!(hint.contains("not hard-proven"), "{hint}");
        assert!(!hint.contains("连接本身可用"), "{hint}");
        assert!(
            !hint.contains("已连接到共享 app-server daemon"),
            "the enclosing check already says the connection is unproven: {hint}"
        );
    }

    /// A detail that already carries the platform evidence is not followed by
    /// the same fact again: the Windows prover's per-client detail ends with
    /// "not hard-proven", so the check must stand down its platform hint.
    #[test]
    fn a_detail_that_says_not_hard_proven_does_not_repeat_the_platform_hint() {
        let detail = "windows exposes the process identity for the daemon at \
                      C:\\Users\\u\\.codex\\app-server-control\\app-server-control.sock, but cola \
                      has no socket descriptor or peer-address prover there: the attachment is \
                      not hard-proven";
        let report = codex_report(
            ClientState::Attached,
            vec![UserClient {
                pid: 9,
                binary: "codex.exe".into(),
                state: UserClientState::Unverified,
                detail: detail.into(),
            }],
        );
        let checks = codex_client_checks(
            Some(&report),
            Some(&TurnProbe::Passed {
                detail: "ok".into(),
                cleanup: None,
            }),
            config::ServerStartPolicy::Auto,
            true,
            true,
        );
        let local = checks
            .iter()
            .find(|check| check.label == "Codex 本地客户端")
            .expect("the local-client check");
        assert_eq!(local.status, CheckStatus::Warn);
        assert_eq!(local.detail.matches("not hard-proven").count(), 1);
        assert!(
            !local.detail.contains(unverified_proof_hint(std::env::consts::OS)),
            "the platform hint repeats the detail: {}",
            local.detail
        );
    }

    /// Every platform's unverified hint is specific to it; an unknown target
    /// gets the neutral text, never the Windows wording.
    #[test]
    fn only_the_windows_hint_names_windows() {
        assert!(unverified_proof_hint("macos").contains("lsof"));
        assert!(unverified_proof_hint("linux").contains("/proc"));
        assert!(unverified_proof_hint("freebsd").contains("此平台"));
        assert!(!unverified_proof_hint("freebsd").contains("Windows"));
    }

    /// A platform prover that could not run is still only a warning: `lsof`
    /// missing on macOS must not fail `cola doctor`.
    #[test]
    fn a_prover_failure_is_a_warning_not_a_doctor_failure() {
        let report = codex_report(
            ClientState::Attached,
            vec![UserClient {
                pid: 9,
                binary: "codex".into(),
                state: UserClientState::Unverified,
                detail: "attachment is not hard-proven: `lsof` is unavailable".into(),
            }],
        );
        let checks = codex_client_checks(
            Some(&report),
            Some(&TurnProbe::Passed {
                detail: "ok".into(),
                cleanup: None,
            }),
            config::ServerStartPolicy::Auto,
            true,
            true,
        );
        let local = checks
            .iter()
            .find(|check| check.label == "Codex 本地客户端")
            .expect("the local-client check");
        assert_eq!(local.status, CheckStatus::Warn);
        assert!(local.detail.contains("`lsof` is unavailable"), "{}", local.detail);
        assert!(
            doctor_ok(&checks),
            "a missing prover is never a failure: {checks:?}"
        );
    }

    /// The acceptance case that a login-shaped check would miss: the provider
    /// fails every turn as a retryable `error`, so doctor must fail.
    #[test]
    fn a_retryable_provider_error_fails_doctor() {
        let report = codex_report(ClientState::Attached, vec![attached_user(77)]);
        let failed = TurnProbe::Failed {
            detail: "the configured provider cannot complete a turn (the server will retry): 401 \
                     Unauthorized"
                .into(),
        };
        let checks = codex_client_checks(
            Some(&report),
            Some(&failed),
            config::ServerStartPolicy::Auto,
            true,
            true,
        );
        assert!(!doctor_ok(&checks), "{checks:?}");
        let turn = checks
            .iter()
            .find(|check| check.label == "Codex 回合")
            .expect("the turn check");
        assert_eq!(turn.status, CheckStatus::Fail);
        assert!(turn.detail.contains("will retry"), "{}", turn.detail);
        assert!(turn.detail.contains("临时线程"), "{}", turn.detail);
        assert!(turn.detail.contains("provider 费用"), "{}", turn.detail);
    }

    /// The passing path: a daemon-attached client and a working provider are
    /// fully green, with no ChatGPT account state read anywhere.
    #[test]
    fn a_daemon_attached_client_with_a_working_provider_passes() {
        let report = report_with_agent_questions("enabled");
        let checks = codex_client_checks(
            Some(&report),
            Some(&TurnProbe::Passed {
                detail: "the configured provider completed a turn (thread thread-1)".into(),
                cleanup: None,
            }),
            config::ServerStartPolicy::Auto,
            true,
            true,
        );
        assert!(doctor_ok(&checks), "{checks:?}");
        assert!(
            checks.iter().all(|check| check.status == CheckStatus::Pass),
            "every Codex check passes: {checks:?}"
        );
        let turn = checks
            .iter()
            .find(|check| check.label == "Codex 回合")
            .expect("the turn check");
        assert!(turn.detail.contains("临时线程"), "{}", turn.detail);
        assert!(turn.detail.contains("provider 费用"), "{}", turn.detail);
        assert!(turn.detail.contains("--no-turn-check"), "{}", turn.detail);
    }

    /// The default is to run the probe; `--no-turn-check` is the opt-out, and
    /// the check then says so instead of passing silently.
    #[test]
    fn the_turn_check_reports_an_explicit_opt_out() {
        let report = codex_report(ClientState::Attached, vec![attached_user(77)]);
        let checks = codex_client_checks(Some(&report), None, config::ServerStartPolicy::Auto, true, true);
        let turn = checks
            .iter()
            .find(|check| check.label == "Codex 回合")
            .expect("the turn check");
        assert_eq!(turn.status, CheckStatus::Warn);
        assert!(turn.detail.contains("--no-turn-check"), "{}", turn.detail);
    }

    /// A client pointed at another endpoint is proven not to share this
    /// daemon: a named failure, not "embedded" and not a silent pass.
    #[test]
    fn an_unreachable_client_fails_doctor() {
        let report = codex_report(
            ClientState::Attached,
            vec![UserClient {
                pid: 9,
                binary: "codex".into(),
                state: UserClientState::Unreachable,
                detail: "points at `ws://host:1`, not the discovered daemon".into(),
            }],
        );
        let checks = codex_client_checks(
            Some(&report),
            Some(&TurnProbe::Passed {
                detail: "ok".into(),
                cleanup: None,
            }),
            config::ServerStartPolicy::Auto,
            true,
            true,
        );
        assert!(!doctor_ok(&checks), "{checks:?}");
        let local = checks
            .iter()
            .find(|check| check.label == "Codex 本地客户端")
            .expect("the local-client check");
        assert_eq!(local.status, CheckStatus::Fail);
        assert!(local.detail.contains("ws://host:1"), "{}", local.detail);
    }

    /// No local client is a Feishu-only deployment: nothing to attach, and
    /// cola's own daemon connection is checked separately. The check passes
    /// with that reason rather than warning or failing.
    #[test]
    fn no_local_client_is_a_feishu_only_pass() {
        let report = codex_report(ClientState::Attached, Vec::new());
        let checks = codex_client_checks(
            Some(&report),
            Some(&TurnProbe::Passed {
                detail: "ok".into(),
                cleanup: None,
            }),
            config::ServerStartPolicy::Auto,
            true,
            true,
        );
        let local = checks
            .iter()
            .find(|check| check.label == "Codex 本地客户端")
            .expect("the local-client check");
        assert_eq!(local.status, CheckStatus::Pass);
        assert!(local.detail.contains("Feishu-only"), "{}", local.detail);
    }

    /// Ticket #883 review: `start_server = "never"` with no daemon must fail,
    /// not warn. The daemon/connection checks are independent of the turn
    /// opt-out — otherwise plain `doctor` exits 0 with no runtime at all.
    #[test]
    fn an_absent_daemon_fails_doctor_even_with_the_turn_check_opted_out() {
        let report = codex_report(ClientState::Absent, Vec::new());
        let checks = codex_client_checks(Some(&report), None, config::ServerStartPolicy::Never, true, true);
        assert!(!doctor_ok(&checks), "{checks:?}");
        let daemon = checks
            .iter()
            .find(|check| check.label == "Codex daemon")
            .expect("the daemon check");
        assert_eq!(daemon.status, CheckStatus::Fail);
        assert!(daemon.detail.contains("daemon start"), "{}", daemon.detail);
        let connection = checks
            .iter()
            .find(|check| check.label == "Codex 连接")
            .expect("the connection check");
        assert_eq!(connection.status, CheckStatus::Fail);
        assert!(connection.detail.contains("启动 daemon"), "{}", connection.detail);
        let turn = checks
            .iter()
            .find(|check| check.label == "Codex 回合")
            .expect("the turn check");
        assert_eq!(
            turn.status,
            CheckStatus::Warn,
            "the opt-out itself stays an explicit warning"
        );
    }

    /// A client that cannot be built is also a runtime failure: doctor must not
    /// pass on unknown daemon/connection state.
    #[test]
    fn a_missing_client_report_fails_the_runtime_checks() {
        let checks = codex_client_checks(None, None, config::ServerStartPolicy::Auto, true, true);
        assert!(!doctor_ok(&checks), "{checks:?}");
        for label in ["Codex daemon", "Codex 连接"] {
            let check = checks
                .iter()
                .find(|check| check.label == label)
                .expect("the runtime check");
            assert_eq!(check.status, CheckStatus::Fail, "{label}: {check:?}");
        }
    }

    fn windows_preconditions(
        elevation: Elevation,
        breakaway: Breakaway,
        socket: SocketBudget,
    ) -> Preconditions {
        Preconditions {
            elevation,
            breakaway,
            socket,
        }
    }

    fn fitting_socket() -> SocketBudget {
        let path = r"C:\Users\u\.codex\app-server-control\app-server-control.sock".to_string();
        let length = path.len();
        SocketBudget::Fits {
            path,
            length,
            limit: 108,
        }
    }

    /// Each Windows precondition is a ✅/⚠️/❌ row with one actionable sentence.
    #[test]
    fn windows_preconditions_render_actionable_rows() {
        let blocked = windows_preconditions(
            Elevation::Elevated,
            Breakaway::Rejected,
            SocketBudget::TooLong {
                path: r"C:\very\long\app-server-control.sock".into(),
                length: 120,
                limit: 108,
            },
        );
        let checks = windows_precondition_checks(&blocked);
        assert_eq!(checks.len(), 3);
        assert!(checks.iter().all(|check| check.status == CheckStatus::Fail));
        let token = checks
            .iter()
            .find(|check| check.label == "Windows 权限令牌")
            .expect("the token row");
        assert!(token.detail.contains("非管理员终端"), "{}", token.detail);
        let launcher = checks
            .iter()
            .find(|check| check.label == "Windows 启动器")
            .expect("the launcher row");
        assert!(launcher.detail.contains("cargo run"), "{}", launcher.detail);
        assert!(launcher.detail.contains("job 对象"), "{}", launcher.detail);
        assert!(launcher.detail.contains("codex.exe"), "{}", launcher.detail);
        let socket = checks
            .iter()
            .find(|check| check.label == "Windows 控制套接字路径")
            .expect("the socket row");
        assert!(socket.detail.contains("CODEX_HOME"), "{}", socket.detail);
        assert!(socket.detail.contains("108"), "{}", socket.detail);

        let healthy = windows_preconditions(Elevation::NotElevated, Breakaway::Allowed, fitting_socket());
        let checks = windows_precondition_checks(&healthy);
        assert!(checks.iter().all(|check| check.status == CheckStatus::Pass));
        let socket = checks
            .iter()
            .find(|check| check.label == "Windows 控制套接字路径")
            .expect("the socket row");
        assert!(
            socket.detail.contains("规范化路径"),
            "the measured spelling is named: {}",
            socket.detail
        );

        // An unproven launcher is a warning, never a failure: the probe could
        // not run, so the job is not named as the cause.
        let unproven = windows_preconditions(
            Elevation::NotElevated,
            Breakaway::Unavailable("spawn failed".into()),
            fitting_socket(),
        );
        let launcher = windows_precondition_checks(&unproven)
            .into_iter()
            .find(|check| check.label == "Windows 启动器")
            .expect("the launcher row");
        assert_eq!(launcher.status, CheckStatus::Warn);
        assert!(!launcher.detail.contains("cargo run"), "{}", launcher.detail);

        // A skipped probe says so and never names the job as the cause.
        let skipped = windows_preconditions(
            Elevation::NotElevated,
            Breakaway::Skipped("控制套接字路径不可用".into()),
            fitting_socket(),
        );
        let launcher = windows_precondition_checks(&skipped)
            .into_iter()
            .find(|check| check.label == "Windows 启动器")
            .expect("the launcher row");
        assert_eq!(launcher.status, CheckStatus::Warn);
        assert!(launcher.detail.contains("未执行"), "{}", launcher.detail);

        // Without a resolvable home the path row warns; the token and launcher
        // rows still render instead of all three vanishing.
        let unlocalized = windows_preconditions(
            Elevation::NotElevated,
            Breakaway::Allowed,
            SocketBudget::Unlocalized("cannot resolve CODEX_HOME".into()),
        );
        let checks = windows_precondition_checks(&unlocalized);
        assert_eq!(checks.len(), 3);
        let socket = checks
            .iter()
            .find(|check| check.label == "Windows 控制套接字路径")
            .expect("the socket row");
        assert_eq!(socket.status, CheckStatus::Warn);
        assert!(socket.detail.contains("CODEX_HOME"), "{}", socket.detail);
    }

    /// An unreadable token is a warning (never the ✅ a failed query used to
    /// produce), it does not block the read-only diagnosis, and it skips the
    /// real-turn probe so no money is spent.
    #[tokio::test]
    async fn an_unknown_token_warns_and_skips_the_turn_probe() {
        let mut mock = crate::bridge::test_support::MockBackend::new(Vec::new());
        mock.client_report = Some(codex_report(ClientState::Attached, vec![attached_user(7)]));
        mock.turn_probe = Some(TurnProbe::Passed {
            detail: "the turn ran".into(),
            cleanup: None,
        });
        let preconditions = windows_preconditions(
            Elevation::Unknown("the Windows token-elevation query failed with error 0x00000005".into()),
            Breakaway::Allowed,
            fitting_socket(),
        );
        let checks = codex_checks(
            Some(&mock),
            true,
            true,
            Some(&preconditions),
            config::ServerStartPolicy::Auto,
        )
        .await;
        let token = checks
            .iter()
            .find(|check| check.label == "Windows 权限令牌")
            .expect("the token row");
        assert_eq!(token.status, CheckStatus::Warn);
        assert!(token.detail.contains("0x00000005"), "{}", token.detail);
        assert!(
            checks.iter().any(|check| check.label == "Codex daemon"),
            "the read-only report still runs: {checks:?}"
        );
        let turn = checks
            .iter()
            .find(|check| check.label == "Codex 回合")
            .expect("the turn row");
        assert_eq!(turn.status, CheckStatus::Warn);
        assert!(turn.detail.contains("已跳过真实回合探测"), "{}", turn.detail);
        assert!(!turn.detail.contains("the turn ran"), "{}", turn.detail);
    }

    /// A rejected breakaway is always ❌, independent of `start_server`: ticket
    /// #952's acceptance names it as a failure rather than a policy-shaped
    /// warning.
    #[tokio::test]
    async fn a_rejected_launcher_fails_doctor() {
        let mut mock = crate::bridge::test_support::MockBackend::new(Vec::new());
        mock.client_report = Some(report_with_agent_questions("enabled"));
        let preconditions =
            windows_preconditions(Elevation::NotElevated, Breakaway::Rejected, fitting_socket());
        let checks = codex_checks(
            Some(&mock),
            false,
            true,
            Some(&preconditions),
            config::ServerStartPolicy::Auto,
        )
        .await;
        let launcher = checks
            .iter()
            .find(|check| check.label == "Windows 启动器")
            .expect("the launcher row");
        assert_eq!(launcher.status, CheckStatus::Fail);
        assert!(!doctor_ok(&checks), "{checks:?}");
        let daemon = checks
            .iter()
            .find(|check| check.label == "Codex daemon")
            .expect("the daemon row still runs");
        assert_eq!(daemon.status, CheckStatus::Pass);
    }

    /// The Windows probe is wired into the doctor client branch rather than
    /// only hand-built [`Preconditions`] being rendered.
    #[cfg(windows)]
    #[tokio::test]
    async fn the_windows_probe_reaches_the_doctor_branch() {
        let preconditions = codex_preconditions().expect("Windows probes its preconditions");
        let active = config::ActiveClient {
            id: "default".into(),
            kind: config::ClientKind::Codex,
            settings: config::ClientSettings::Codex(config::CodexConfig::default()),
        };
        let checks =
            crate::preflight::client_branch_checks(&active, None, false, true, Some(preconditions)).await;
        for label in ["Windows 权限令牌", "Windows 启动器", "Windows 控制套接字路径"] {
            assert!(
                checks.iter().any(|check| check.label == label),
                "missing {label}: {checks:?}"
            );
        }
    }

    /// Non-Windows builds keep the old rows exactly: the probe has nothing to
    /// report, so the Codex branch has no Windows rows.
    #[cfg(not(windows))]
    #[test]
    fn non_windows_builds_have_no_windows_preconditions() {
        assert!(codex_preconditions().is_none());
    }

    /// An elevated token reports ❌ and stops the Codex branch before any
    /// report/probe — the daemon is not started and no proxy is spawned.
    #[tokio::test]
    async fn an_elevated_token_skips_the_codex_diagnosis() {
        let mut mock = crate::bridge::test_support::MockBackend::new(Vec::new());
        mock.client_report = Some(codex_report(ClientState::Attached, vec![attached_user(7)]));
        mock.turn_probe = Some(TurnProbe::Passed {
            detail: "the turn ran".into(),
            cleanup: None,
        });
        let preconditions = windows_preconditions(Elevation::Elevated, Breakaway::Allowed, fitting_socket());
        let checks = codex_checks(
            Some(&mock),
            true,
            true,
            Some(&preconditions),
            config::ServerStartPolicy::Auto,
        )
        .await;
        assert!(!doctor_ok(&checks), "{checks:?}");
        assert!(
            checks.iter().all(|check| check.label != "Codex daemon"),
            "the runtime report must not run: {checks:?}"
        );
        assert!(
            checks.iter().all(|check| check.label != "Codex 回合"),
            "the turn probe must not run: {checks:?}"
        );
        let skipped = checks
            .iter()
            .find(|check| check.label == "Codex 诊断")
            .expect("the skip row");
        assert!(skipped.detail.contains("不会尝试启动"), "{}", skipped.detail);
    }

    /// An over-budget control path is reported before any spawn, so the proxy
    /// child is never started.
    #[tokio::test]
    async fn an_over_budget_control_path_skips_the_proxy_diagnosis() {
        let mut mock = crate::bridge::test_support::MockBackend::new(Vec::new());
        mock.client_report = Some(codex_report(ClientState::Attached, vec![attached_user(7)]));
        let preconditions = windows_preconditions(
            Elevation::NotElevated,
            Breakaway::Allowed,
            SocketBudget::TooLong {
                path: r"C:\very\long\app-server-control.sock".into(),
                length: 120,
                limit: 108,
            },
        );
        let checks = codex_checks(
            Some(&mock),
            false,
            true,
            Some(&preconditions),
            config::ServerStartPolicy::Auto,
        )
        .await;
        assert!(!doctor_ok(&checks), "{checks:?}");
        assert!(
            checks.iter().all(|check| check.label != "Codex daemon"),
            "the proxy must not be spawned: {checks:?}"
        );
        let socket = checks
            .iter()
            .find(|check| check.label == "Windows 控制套接字路径")
            .expect("the socket row");
        assert_eq!(socket.status, CheckStatus::Fail);
        assert!(socket.detail.contains("CODEX_HOME"), "{}", socket.detail);
    }

    fn report_with_agent_questions(value: &str) -> ClientReport {
        let mut report = codex_report(ClientState::Attached, vec![attached_user(77)]);
        report.capabilities.push(crate::backend::lifecycle::Capability {
            name: "agent_questions".into(),
            value: value.into(),
        });
        report
    }

    fn passing_turn() -> TurnProbe {
        TurnProbe::Passed {
            detail: "ok".into(),
            cleanup: None,
        }
    }

    #[test]
    fn agent_questions_enabled_passes_and_names_the_feature() {
        let report = report_with_agent_questions("enabled");
        let checks = codex_client_checks(
            Some(&report),
            Some(&passing_turn()),
            config::ServerStartPolicy::Auto,
            true,
            true,
        );
        let check = checks
            .iter()
            .find(|check| check.label == "Codex 提问")
            .expect("the agent-question check");
        assert_eq!(check.status, CheckStatus::Pass);
        assert!(
            check.detail.contains("default_mode_request_user_input"),
            "{}",
            check.detail
        );
        assert!(check.detail.contains("Feishu"), "{}", check.detail);
        assert!(doctor_ok(&checks));
    }

    #[test]
    fn agent_questions_off_warns_with_the_exact_config() {
        let report = report_with_agent_questions("off");
        let checks = codex_client_checks(
            Some(&report),
            Some(&passing_turn()),
            config::ServerStartPolicy::Auto,
            true,
            true,
        );
        let check = checks
            .iter()
            .find(|check| check.label == "Codex 提问")
            .expect("the agent-question check");
        assert_eq!(check.status, CheckStatus::Warn);
        assert!(
            check
                .detail
                .contains("[features] default_mode_request_user_input = true"),
            "{}",
            check.detail
        );
        assert!(check.detail.contains("~/.codex/config.toml"), "{}", check.detail);
        assert!(check.detail.contains("重启"), "{}", check.detail);
        assert!(check.detail.contains("文本"), "{}", check.detail);
        assert!(check.detail.contains("MCP"), "{}", check.detail);
        assert!(doctor_ok(&checks), "a warning must not fail doctor");
    }

    #[test]
    fn agent_questions_unknown_warns_without_failing_doctor() {
        let report = report_with_agent_questions("unknown");
        let checks = codex_client_checks(
            Some(&report),
            Some(&passing_turn()),
            config::ServerStartPolicy::Auto,
            true,
            true,
        );
        let check = checks
            .iter()
            .find(|check| check.label == "Codex 提问")
            .expect("the agent-question check");
        assert_eq!(check.status, CheckStatus::Warn);
        assert!(check.detail.contains("无法读取"), "{}", check.detail);
        assert!(check.detail.contains("不影响其他检查"), "{}", check.detail);
        assert!(doctor_ok(&checks));
    }

    /// The row exists only for an attached client: an absent daemon has no
    /// feature state to report, and its own checks already fail.
    #[test]
    fn the_agent_questions_row_requires_an_attached_client() {
        let report = codex_report(ClientState::Absent, Vec::new());
        let checks = codex_client_checks(Some(&report), None, config::ServerStartPolicy::Auto, true, true);
        assert!(
            checks.iter().all(|check| check.label != "Codex 提问"),
            "{checks:?}"
        );
    }

    /// A working provider whose probe could not clean up is not a clean pass:
    /// the diagnostic says the write was left behind.
    #[test]
    fn a_cleanup_failure_is_surfaced_as_a_warning() {
        let report = codex_report(ClientState::Attached, vec![attached_user(77)]);
        let checks = codex_client_checks(
            Some(&report),
            Some(&TurnProbe::Passed {
                detail: "the provider completed a turn".into(),
                cleanup: Some("thread/delete timed out after 5s".into()),
            }),
            config::ServerStartPolicy::Auto,
            true,
            true,
        );
        let turn = checks
            .iter()
            .find(|check| check.label == "Codex 回合")
            .expect("the turn check");
        assert_eq!(turn.status, CheckStatus::Warn);
        assert!(turn.detail.contains("未能清理"), "{}", turn.detail);
        assert!(turn.detail.contains("thread/delete"), "{}", turn.detail);
    }

    #[test]
    fn multiple_servers_check_warns_only_above_one() {
        assert_eq!(multiple_servers_check(None).status, CheckStatus::Pass);
        assert_eq!(
            multiple_servers_check(Some(&sample_status().server.unwrap())).status,
            CheckStatus::Pass
        );
        let many = ServerStatus {
            url: "http://localhost:49374".into(),
            pid: 7,
            generation: Some("v2".into()),
            evidence: String::new(),
            other_servers: vec![OtherServer {
                url: "http://localhost:4096".into(),
                pid: 9,
            }],
        };
        let check = multiple_servers_check(Some(&many));
        assert_eq!(check.status, CheckStatus::Warn);
        assert!(check.detail.contains("canonical http://localhost:49374 (PID 7)"));
        assert!(check.detail.contains("http://localhost:4096 (PID 9)"));
    }

    #[test]
    fn config_state_reports_missing_broken_and_valid() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("none.toml");
        let s = ConfigState::from_env(missing.to_str());
        assert_eq!(s.path.as_deref(), Some(missing.as_path()));
        assert!(s.cfg().is_none());
        assert!(!s.ok());

        let broken = dir.path().join("broken.toml");
        std::fs::write(&broken, "not = valid = toml").unwrap();
        let s = ConfigState::from_env(broken.to_str());
        assert!(s.cfg().is_none());
        assert!(!s.ok(), "a path that fails to parse is not ok");

        let good = dir.path().join("good.toml");
        std::fs::write(&good, "[feishu]\napp_id = \"a\"\napp_secret = \"b\"\n").unwrap();
        let s = ConfigState::from_env(good.to_str());
        assert!(s.cfg().is_some());
        assert!(s.ok());
    }

    /// The report's generation override follows the **active** Agent Client
    /// (#872/#875): with `default_client = "ada"`, `[opencode] generation =
    /// "v1"` must not leak into the line — `ada`'s `v2` is what boot and the
    /// probe use.
    #[test]
    fn the_reported_generation_override_is_the_active_clients() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cola.toml");
        std::fs::write(
            &path,
            r#"
[feishu]
app_id = "cli_test"
app_secret = "secret"

[bridge]
default_client = "ada"

[opencode]
url = "http://localhost:1111"
generation = "v1"

[clients.ada]
kind = "opencode"
url = "http://localhost:2222"
generation = "v2"
"#,
        )
        .unwrap();

        let state = ConfigState::from_env(path.to_str());
        assert_eq!(effective_generation_override(&state), "v2");
    }

    #[test]
    fn lock_check_never_silently_passes_a_stale_or_foreign_lock() {
        assert_eq!(lock_check(crate::LockState::Absent).status, CheckStatus::Pass);
        assert_eq!(lock_check(crate::LockState::Held(42)).status, CheckStatus::Pass);
        // A dead PID must not read as a healthy pass.
        assert_eq!(lock_check(crate::LockState::Stale(42)).status, CheckStatus::Warn);
        assert_eq!(
            lock_check(crate::LockState::Foreign(42)).status,
            CheckStatus::Warn
        );
        // A malformed lock file is a failure, not a healthy pass.
        assert_eq!(lock_check(crate::LockState::Malformed).status, CheckStatus::Fail);
    }

    #[test]
    fn log_check_reports_present_and_missing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cola.log");
        std::fs::write(&file, b"hello\n").unwrap();
        assert_eq!(log_check(&file).status, CheckStatus::Pass);

        let never = dir.path().join("never.log");
        assert_eq!(log_check(&never).status, CheckStatus::Pass); // parent exists

        let gone = dir.path().join("gone").join("cola.log");
        assert_eq!(log_check(&gone).status, CheckStatus::Warn); // parent missing

        // A directory at the log path can never be appended to: a failure, not
        // a pass.
        let as_dir = dir.path().join("logs-dir");
        std::fs::create_dir(&as_dir).unwrap();
        assert_eq!(log_check(&as_dir).status, CheckStatus::Fail);
    }

    #[test]
    fn doctor_ok_fails_only_on_a_failing_check() {
        let pass = Check::pass("a", "fine");
        let warn = Check::warn("b", "meh");
        let fail = Check::fail("c", "broken");
        assert!(doctor_ok(&[pass.clone(), warn.clone()]));
        assert!(!doctor_ok(&[pass, fail]));
    }

    #[test]
    fn render_doctor_summarizes_all_three_kinds() {
        let checks = [
            Check::pass("配置", "/x/cola.toml"),
            Check::warn("服务器", "未发现"),
            Check::fail("飞书", "认证失败"),
        ];
        let text = render_doctor(&checks);
        assert!(text.contains("✅ 配置: /x/cola.toml"));
        assert!(text.contains("⚠️ 服务器: 未发现"));
        assert!(text.contains("❌ 飞书: 认证失败"));
        assert!(text.contains("3 项检查，1 通过，1 警告，1 失败"));
    }

    #[test]
    fn the_windows_companion_launcher_matches_its_sibling_cola_binary() {
        let dir = tempfile::tempdir().unwrap();
        let cola = dir.path().join("cola.exe");
        let launcher = dir.path().join("cola-companion.exe");
        assert!(registered_binary_matches(&launcher, &cola));
        assert!(!registered_binary_matches(&dir.path().join("other.exe"), &cola));
    }

    #[test]
    fn paths_equal_follows_existing_files_and_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cola");
        std::fs::write(&file, b"x").unwrap();
        assert!(paths_equal(&file, &file));
        assert!(!paths_equal(&file, &dir.path().join("other")));
    }

    #[test]
    fn which_opencode_finds_an_executable_on_path() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join(OPENCODE_BIN_NAMES[0]);
        std::fs::write(&bin, b"#!/bin/sh\n").unwrap();
        make_executable(&bin);
        assert_eq!(which_opencode_in(Some(dir.path().as_os_str())), Some(bin));
    }

    #[cfg(unix)]
    #[test]
    fn which_opencode_skips_a_non_executable_file() {
        // A same-named file without an execute bit cannot be spawned, so PATH
        // lookup must not report it as found.
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join(OPENCODE_BIN_NAMES[0]);
        std::fs::write(&bin, b"#!/bin/sh\n").unwrap();
        let mut perms = std::fs::metadata(&bin).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o644);
        std::fs::set_permissions(&bin, perms).unwrap();
        assert_eq!(which_opencode_in(Some(dir.path().as_os_str())), None);
    }

    #[test]
    fn which_opencode_returns_none_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(which_opencode_in(Some(dir.path().as_os_str())), None);
        assert_eq!(which_opencode_in(None), None);
    }

    #[test]
    fn binary_check_searches_the_supervisor_path_not_the_caller() {
        // The false-green from #717: opencode is on the invoking shell's PATH
        // (installed after `cola autostart enable`) but not on the unit's
        // snapshotted PATH, where the daemon will actually look.
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join(OPENCODE_BIN_NAMES[0]);
        std::fs::write(&bin, b"#!/bin/sh\n").unwrap();
        make_executable(&bin);

        let check = binary_check_for(
            SearchPath::Known {
                value: "/nonexistent/cola-unit-path".to_string(),
                label: "自启动 PATH",
            },
            Some(dir.path().as_os_str().to_owned()),
            false,
        );
        assert_eq!(check.status, CheckStatus::Warn);
        assert!(
            check.detail.contains("/nonexistent/cola-unit-path"),
            "the searched PATH must be named: {}",
            check.detail
        );
        assert!(
            check.detail.contains("当前 PATH 在"),
            "the mismatch must be named: {}",
            check.detail
        );
    }

    #[test]
    fn binary_check_passes_on_the_supervisor_path() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join(OPENCODE_BIN_NAMES[0]);
        std::fs::write(&bin, b"#!/bin/sh\n").unwrap();
        make_executable(&bin);

        let unit_path = dir.path().display().to_string();
        let check = binary_check_for(
            SearchPath::Known {
                value: unit_path.clone(),
                label: "自启动 PATH",
            },
            Some(std::ffi::OsString::from("/nonexistent/caller-path")),
            false,
        );
        assert_eq!(check.status, CheckStatus::Pass);
        assert!(
            check.detail.contains(&unit_path),
            "the searched PATH must be named: {}",
            check.detail
        );
        assert!(
            check.detail.contains("当前 shell 的 PATH 不同"),
            "a differing caller PATH is surfaced: {}",
            check.detail
        );
    }

    #[test]
    fn binary_check_falls_back_to_the_caller_without_a_supervisor() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join(OPENCODE_BIN_NAMES[0]);
        std::fs::write(&bin, b"#!/bin/sh\n").unwrap();
        make_executable(&bin);
        let check = binary_check_for(SearchPath::Caller, Some(dir.path().as_os_str().to_owned()), false);
        assert_eq!(check.status, CheckStatus::Pass);
    }

    #[test]
    fn binary_check_warns_when_the_caller_path_lacks_opencode() {
        let check = binary_check_for(
            SearchPath::Caller,
            Some(std::ffi::OsString::from("/nonexistent/caller-path")),
            false,
        );
        assert_eq!(check.status, CheckStatus::Warn);
        assert!(check.detail.contains("`opencode`"), "{}", check.detail);
    }

    /// A registered supervisor whose merged PATH could not be read must warn,
    /// not pass on the base file's PATH: a drop-in may override it (#717).
    #[test]
    fn binary_check_warns_when_the_supervisor_path_is_unknown() {
        let check = binary_check_for(
            SearchPath::Unknown {
                base: Some("/base/unit/bin".to_string()),
            },
            Some(std::ffi::OsString::from("/nonexistent/caller-path")),
            false,
        );
        assert_eq!(check.status, CheckStatus::Warn);
        assert!(check.detail.contains("无法确定"), "{}", check.detail);
        assert!(
            check.detail.contains("/base/unit/bin"),
            "the base PATH is named for diagnosis: {}",
            check.detail
        );
    }

    #[test]
    fn binary_check_names_where_the_searched_path_came_from() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join(OPENCODE_BIN_NAMES[0]);
        std::fs::write(&bin, b"#!/bin/sh\n").unwrap();
        make_executable(&bin);
        let check = binary_check_for(
            SearchPath::Known {
                value: dir.path().display().to_string(),
                label: "运行中 daemon 的 PATH",
            },
            Some(std::ffi::OsString::from("/nonexistent/caller-path")),
            false,
        );
        assert_eq!(check.status, CheckStatus::Pass);
        assert!(
            check.detail.contains("运行中 daemon 的 PATH"),
            "the report names the source: {}",
            check.detail
        );
    }

    /// The lookup must accept a PATH parsed out of a systemd unit, not just a
    /// caller-supplied string (acceptance in #717).
    #[cfg(target_os = "linux")]
    #[test]
    fn which_opencode_follows_a_parsed_unit_path() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join(OPENCODE_BIN_NAMES[0]);
        std::fs::write(&bin, b"#!/bin/sh\n").unwrap();
        make_executable(&bin);
        let unit = format!("[Service]\nEnvironment=PATH={}\n", dir.path().display());
        let parsed = crate::autostart::parse_environment_path(&unit).expect("the unit sets PATH");
        assert_eq!(which_opencode_in(Some(std::ffi::OsStr::new(&parsed))), Some(bin));
    }

    /// `chmod +x` where it exists; a no-op elsewhere.
    fn make_executable(path: &Path) {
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

    fn feishu_test_client(server: &crate::test_http::TestHttpServer) -> crate::feishu::client::Client {
        crate::feishu::client::Client::for_test_server(
            config::FeishuConfig {
                app_id: "cli_test".into(),
                app_secret: "s3cr3t".into(),
            },
            server.base_url(),
        )
    }

    fn route_feishu_token(server: &crate::test_http::TestHttpServer) {
        server.route(
            "POST",
            "/open-apis/auth/v3/tenant_access_token/internal",
            200,
            r#"{"code":0,"msg":"ok","tenant_access_token":"t-token","expire":7200}"#,
        );
        server.route(
            "GET",
            "/open-apis/bot/v3/info",
            200,
            r#"{"code":0,"msg":"ok","bot":{"open_id":"ou_bot"}}"#,
        );
    }

    fn manifest_scope_names() -> Vec<&'static str> {
        manifest::SCOPES.iter().map(|scope| scope.name).collect()
    }

    fn manifest_required_scope_names() -> Vec<&'static str> {
        manifest::required_scopes().collect()
    }

    fn app_info_body(scopes: &[&str], callbacks: &[&str], online: &str, unaudit: &str) -> String {
        serde_json::json!({
            "code": 0,
            "msg": "ok",
            "data": {
                "app": {
                    "online_version_id": online,
                    "unaudit_version_id": unaudit,
                    "scopes": scopes
                        .iter()
                        .map(|scope| serde_json::json!({"scope": scope}))
                        .collect::<Vec<_>>(),
                    "callback_info": {"subscribed_callbacks": callbacks},
                }
            }
        })
        .to_string()
    }

    fn scope_grants_body(granted: &[&str]) -> String {
        serde_json::json!({
            "code": 0,
            "msg": "ok",
            "data": {
                "scopes": granted
                    .iter()
                    .map(|scope| serde_json::json!({"scope_name": scope, "grant_status": 1}))
                    .collect::<Vec<_>>(),
            }
        })
        .to_string()
    }

    fn scope_grants_with_denied(granted: &[&str], denied: &[&str]) -> String {
        let items = granted
            .iter()
            .map(|scope| serde_json::json!({"scope_name": scope, "grant_status": 1}))
            .chain(
                denied
                    .iter()
                    .map(|scope| serde_json::json!({"scope_name": scope, "grant_status": 2})),
            )
            .collect::<Vec<_>>();
        serde_json::json!({
            "code": 0,
            "msg": "ok",
            "data": {"scopes": items}
        })
        .to_string()
    }

    fn app_version_body(status: i64, events: &[&str]) -> String {
        app_version_body_with_ability(status, events, serde_json::json!({"bot": {}}))
    }

    fn app_version_body_without_bot(status: i64, events: &[&str]) -> String {
        app_version_body_with_ability(status, events, serde_json::json!({}))
    }

    fn app_version_body_with_ability(status: i64, events: &[&str], ability: serde_json::Value) -> String {
        serde_json::json!({
            "code": 0,
            "msg": "ok",
            "data": {
                "app_version": {
                    "status": status,
                    "ability": ability,
                    "events": events,
                    "event_infos": [],
                }
            }
        })
        .to_string()
    }

    fn route_feishu_state(
        server: &crate::test_http::TestHttpServer,
        app_info: String,
        version: String,
        grants: String,
    ) {
        route_feishu_token(server);
        server.route(
            "GET",
            "/open-apis/application/v6/applications/cli_test",
            200,
            app_info,
        );
        server.route(
            "GET",
            "/open-apis/application/v6/applications/cli_test/app_versions/",
            200,
            version,
        );
        server.route("GET", "/open-apis/application/v6/scopes", 200, grants);
    }

    fn route_feishu_versioned_state(
        server: &crate::test_http::TestHttpServer,
        app_info: String,
        versions: &[(&str, String)],
        grants: String,
    ) {
        route_feishu_token(server);
        server.route(
            "GET",
            "/open-apis/application/v6/applications/cli_test",
            200,
            app_info,
        );
        for (version_id, body) in versions {
            let path = format!("/open-apis/application/v6/applications/cli_test/app_versions/{version_id}");
            server.route("GET", &path, 200, body.clone());
        }
        server.route("GET", "/open-apis/application/v6/scopes", 200, grants);
    }

    fn route_healthy_feishu_state(server: &crate::test_http::TestHttpServer) {
        let scopes = manifest_scope_names();
        route_feishu_state(
            server,
            app_info_body(&scopes, manifest::CALLBACKS, "oav_online", ""),
            app_version_body(1, manifest::EVENTS),
            scope_grants_body(&scopes),
        );
    }

    async fn feishu_checks_for(server: &crate::test_http::TestHttpServer) -> Vec<Check> {
        let client = feishu_test_client(server);
        feishu_checks(&client, "cli_test").await
    }

    #[tokio::test]
    async fn doctor_reports_a_healthy_feishu_app() {
        let server = crate::test_http::TestHttpServer::start().await;
        route_healthy_feishu_state(&server);
        let checks = feishu_checks_for(&server).await;
        let text = render_doctor(&checks);
        for row in [
            "✅ 飞书应用权限:",
            "✅ 飞书事件订阅:",
            "✅ 飞书机器人能力:",
            "✅ 飞书卡片回调:",
            "✅ 飞书应用发布:",
            "✅ 飞书应用审批:",
        ] {
            assert!(text.contains(row), "missing row {row}: {text}");
        }
        assert!(doctor_ok(&checks), "healthy app exits 0: {text}");
        assert!(!text.contains("s3cr3t"), "secret must not be printed: {text}");
        assert!(!text.contains("t-token"), "token must not be printed: {text}");
        let requests = server.requests();
        assert!(
            requests.iter().all(|request| request.method == "GET"
                || request.path == "/open-apis/auth/v3/tenant_access_token/internal"),
            "doctor read-back is GET-only apart from the token exchange: {requests:?}"
        );
        assert!(
            requests
                .iter()
                .all(|request| !request.path.contains("scopes/apply") && !request.path.contains("publish")),
            "doctor must not write app state: {requests:?}"
        );
    }

    #[tokio::test]
    async fn doctor_reports_missing_scopes_with_exact_names() {
        let server = crate::test_http::TestHttpServer::start().await;
        let scopes: Vec<&str> = manifest_scope_names()
            .into_iter()
            .filter(|scope| *scope != "im:chat:readonly")
            .collect();
        let grants: Vec<&str> = manifest_scope_names()
            .into_iter()
            .filter(|scope| *scope != "contact:user.base:readonly")
            .collect();
        route_feishu_state(
            &server,
            app_info_body(&scopes, manifest::CALLBACKS, "oav_online", ""),
            app_version_body(1, manifest::EVENTS),
            scope_grants_body(&grants),
        );
        let checks = feishu_checks_for(&server).await;
        let text = render_doctor(&checks);
        assert!(text.contains("❌ 飞书应用权限:"), "{text}");
        assert!(text.contains("`im:chat:readonly`"), "{text}");
        assert!(text.contains("`contact:user.base:readonly`"), "{text}");
        assert!(
            text.contains("https://open.feishu.cn/app/cli_test/auth"),
            "missing scope row carries the console deep link: {text}"
        );
        assert!(!doctor_ok(&checks), "missing required scopes exit non-zero");
    }

    #[tokio::test]
    async fn doctor_reports_a_missing_event() {
        let server = crate::test_http::TestHttpServer::start().await;
        let scopes = manifest_scope_names();
        route_feishu_state(
            &server,
            app_info_body(&scopes, manifest::CALLBACKS, "oav_online", ""),
            app_version_body(1, &[]),
            scope_grants_body(&scopes),
        );
        let checks = feishu_checks_for(&server).await;
        let text = render_doctor(&checks);
        assert!(text.contains("❌ 飞书事件订阅:"), "{text}");
        assert!(text.contains("`im.message.receive_v1`"), "{text}");
        assert!(!doctor_ok(&checks), "missing event exits non-zero");
    }

    #[tokio::test]
    async fn doctor_reports_missing_bot_capability_as_a_named_failure() {
        let server = crate::test_http::TestHttpServer::start().await;
        let scopes = manifest_scope_names();
        route_feishu_state(
            &server,
            app_info_body(&scopes, manifest::CALLBACKS, "oav_online", ""),
            app_version_body_without_bot(1, manifest::EVENTS),
            scope_grants_body(&scopes),
        );
        let checks = feishu_checks_for(&server).await;
        let text = render_doctor(&checks);
        assert!(text.contains("❌ 飞书机器人能力:"), "{text}");
        assert!(text.contains("ability.bot"), "{text}");
        assert!(text.contains("开发者后台"), "console guidance: {text}");
        assert!(
            text.contains("https://open.feishu.cn/app/cli_test/auth"),
            "missing bot capability row carries the console deep link: {text}"
        );
        assert!(!doctor_ok(&checks), "missing bot capability exits non-zero");
    }

    #[tokio::test]
    async fn doctor_reads_back_app_checks_when_bot_info_fails_after_token_exchange() {
        let server = crate::test_http::TestHttpServer::start().await;
        let scopes = manifest_scope_names();
        server.route(
            "POST",
            "/open-apis/auth/v3/tenant_access_token/internal",
            200,
            r#"{"code":0,"msg":"ok","tenant_access_token":"t-token","expire":7200}"#,
        );
        server.route(
            "GET",
            "/open-apis/bot/v3/info",
            200,
            r#"{"code":10003,"msg":"bot unavailable"}"#,
        );
        server.route(
            "GET",
            "/open-apis/application/v6/applications/cli_test",
            200,
            app_info_body(&scopes, manifest::CALLBACKS, "oav_online", ""),
        );
        server.route(
            "GET",
            "/open-apis/application/v6/applications/cli_test/app_versions/",
            200,
            app_version_body_without_bot(1, manifest::EVENTS),
        );
        server.route(
            "GET",
            "/open-apis/application/v6/scopes",
            200,
            scope_grants_body(&scopes),
        );
        let checks = feishu_checks_for(&server).await;
        let text = render_doctor(&checks);
        assert!(text.contains("❌ 飞书凭证:"), "{text}");
        assert!(text.contains("读取 bot 信息失败"), "{text}");
        assert!(text.contains("❌ 飞书机器人能力:"), "{text}");
        assert!(text.contains("ability.bot"), "{text}");
        assert!(text.contains("开发者后台"), "console guidance: {text}");
        assert!(
            text.contains("https://open.feishu.cn/app/cli_test/auth"),
            "console deep link: {text}"
        );
        assert!(text.contains("✅ 飞书应用权限:"), "{text}");
        assert!(text.contains("✅ 飞书卡片回调:"), "{text}");
        assert!(!text.contains("s3cr3t"), "secret must not be printed: {text}");
        assert!(!text.contains("t-token"), "token must not be printed: {text}");
        assert!(!doctor_ok(&checks), "bot info failure exits non-zero: {text}");
    }

    #[tokio::test]
    async fn doctor_skips_app_readback_when_token_exchange_fails() {
        let server = crate::test_http::TestHttpServer::start().await;
        let scopes = manifest_scope_names();
        server.route(
            "POST",
            "/open-apis/auth/v3/tenant_access_token/internal",
            200,
            r#"{"code":10003,"msg":"invalid app credentials"}"#,
        );
        server.route(
            "GET",
            "/open-apis/application/v6/applications/cli_test",
            200,
            app_info_body(&scopes, manifest::CALLBACKS, "oav_online", ""),
        );
        let checks = feishu_checks_for(&server).await;
        let text = render_doctor(&checks);
        assert!(text.contains("❌ 飞书凭证:"), "{text}");
        assert!(text.contains("认证失败"), "{text}");
        assert!(
            !text.contains("飞书应用权限:"),
            "failed token exchange must skip read-back: {text}"
        );
        assert!(!text.contains("s3cr3t"), "secret must not be printed: {text}");
        assert!(!doctor_ok(&checks), "credential failure exits non-zero: {text}");
        let requests = server.requests();
        assert_eq!(
            requests.len(),
            1,
            "only the token exchange is attempted: {requests:?}"
        );
        assert_eq!(
            requests[0].path,
            "/open-apis/auth/v3/tenant_access_token/internal"
        );
    }

    #[tokio::test]
    async fn doctor_reports_a_missing_callback() {
        let server = crate::test_http::TestHttpServer::start().await;
        let scopes = manifest_scope_names();
        route_feishu_state(
            &server,
            app_info_body(&scopes, &[], "oav_online", ""),
            app_version_body(1, manifest::EVENTS),
            scope_grants_body(&scopes),
        );
        let checks = feishu_checks_for(&server).await;
        let text = render_doctor(&checks);
        assert!(text.contains("❌ 飞书卡片回调:"), "{text}");
        assert!(text.contains("`card.action.trigger`"), "{text}");
        assert!(!doctor_ok(&checks), "missing callback exits non-zero");
    }

    #[tokio::test]
    async fn doctor_reports_pending_approval_as_a_warning_not_a_failure() {
        let server = crate::test_http::TestHttpServer::start().await;
        let scopes = manifest_scope_names();
        route_feishu_state(
            &server,
            app_info_body(&scopes, manifest::CALLBACKS, "", "oav_review"),
            app_version_body(3, manifest::EVENTS),
            scope_grants_body(&scopes),
        );
        let checks = feishu_checks_for(&server).await;
        let text = render_doctor(&checks);
        assert!(text.contains("⚠️ 飞书应用审批:"), "{text}");
        assert!(text.contains("待审批"), "{text}");
        assert!(!text.contains("❌ 飞书应用发布:"), "{text}");
        assert!(
            doctor_ok(&checks),
            "pending approval must not exit non-zero: {text}"
        );
    }

    #[tokio::test]
    async fn doctor_reports_a_rejected_version_with_a_repair_hint() {
        let server = crate::test_http::TestHttpServer::start().await;
        let scopes = manifest_scope_names();
        route_feishu_state(
            &server,
            app_info_body(&scopes, manifest::CALLBACKS, "oav_rejected", ""),
            app_version_body(2, manifest::EVENTS),
            scope_grants_body(&scopes),
        );
        let checks = feishu_checks_for(&server).await;
        let text = render_doctor(&checks);
        assert!(text.contains("❌ 飞书应用审批:"), "{text}");
        assert!(text.contains("被拒绝"), "{text}");
        assert!(text.contains("cola setup"), "the repair hint names setup: {text}");
        assert!(!doctor_ok(&checks), "rejected version exits non-zero");
    }

    #[tokio::test]
    async fn doctor_reports_an_unpublished_app() {
        let server = crate::test_http::TestHttpServer::start().await;
        let scopes = manifest_scope_names();
        route_feishu_state(
            &server,
            app_info_body(&scopes, manifest::CALLBACKS, "", ""),
            app_version_body(4, &[]),
            scope_grants_body(&scopes),
        );
        let checks = feishu_checks_for(&server).await;
        let text = render_doctor(&checks);
        assert!(text.contains("❌ 飞书应用发布:"), "{text}");
        assert!(text.contains("未发布"), "{text}");
        assert!(!doctor_ok(&checks), "unpublished app exits non-zero");
    }

    #[tokio::test]
    async fn doctor_names_missing_self_read_permission() {
        let server = crate::test_http::TestHttpServer::start().await;
        route_feishu_token(&server);
        server.route(
            "GET",
            "/open-apis/application/v6/applications/cli_test",
            400,
            r#"{"code":99991672,"msg":"no permission"}"#,
        );
        let checks = feishu_checks_for(&server).await;
        let text = render_doctor(&checks);
        assert!(text.contains("❌ 飞书应用自检权限:"), "{text}");
        assert!(text.contains("application:application:self_manage"), "{text}");
        assert!(text.contains("99991672"), "{text}");
        assert!(text.contains("cola setup"), "{text}");
        assert!(!doctor_ok(&checks), "missing self-read permission exits non-zero");
    }

    #[tokio::test]
    async fn doctor_names_an_app_not_installed_in_the_tenant() {
        let server = crate::test_http::TestHttpServer::start().await;
        route_feishu_token(&server);
        server.route(
            "GET",
            "/open-apis/application/v6/applications/cli_test",
            200,
            app_info_body(&manifest_scope_names(), manifest::CALLBACKS, "oav_online", ""),
        );
        server.route(
            "GET",
            "/open-apis/application/v6/scopes",
            400,
            r#"{"code":212100,"msg":"app not install"}"#,
        );
        let checks = feishu_checks_for(&server).await;
        let text = render_doctor(&checks);
        assert!(text.contains("❌ 飞书应用安装状态:"), "{text}");
        assert!(text.contains("212100"), "{text}");
        assert!(text.contains("cola setup"), "{text}");
        assert!(!doctor_ok(&checks), "app not installed exits non-zero");
    }

    #[tokio::test]
    async fn doctor_warns_only_when_the_optional_scope_is_absent() {
        let server = crate::test_http::TestHttpServer::start().await;
        let required = manifest_required_scope_names();
        route_feishu_state(
            &server,
            app_info_body(&required, manifest::CALLBACKS, "oav_online", ""),
            app_version_body(1, manifest::EVENTS),
            scope_grants_body(&required),
        );
        let checks = feishu_checks_for(&server).await;
        let text = render_doctor(&checks);
        assert!(text.contains("⚠️ 飞书应用权限:"), "{text}");
        assert!(text.contains(manifest::INSTANT_REMINDER_SCOPE), "{text}");
        assert!(text.contains("cola setup --include-optional"), "{text}");
        assert!(
            text.contains(&manifest::console_app_url("cli_test")),
            "optional scope row carries the console deep link: {text}"
        );
        assert!(!text.contains("❌ 飞书应用权限:"), "{text}");
        assert!(
            doctor_ok(&checks),
            "optional scope alone must not fail doctor: {text}"
        );
    }

    #[tokio::test]
    async fn doctor_optional_scope_ungranted_points_at_console_not_setup_update() {
        let server = crate::test_http::TestHttpServer::start().await;
        let required = manifest_required_scope_names();
        let mut configured = required.clone();
        configured.push(manifest::INSTANT_REMINDER_SCOPE);
        route_feishu_state(
            &server,
            app_info_body(&configured, manifest::CALLBACKS, "oav_online", ""),
            app_version_body(1, manifest::EVENTS),
            scope_grants_body(&required),
        );
        let checks = feishu_checks_for(&server).await;
        let text = render_doctor(&checks);
        assert!(text.contains("⚠️ 飞书应用权限:"), "{text}");
        assert!(text.contains(manifest::INSTANT_REMINDER_SCOPE), "{text}");
        assert!(!text.contains("cola setup --include-optional"), "{text}");
        assert!(
            text.contains(&manifest::console_app_url("cli_test")),
            "ungranted optional scope points at the console: {text}"
        );
        assert!(
            doctor_ok(&checks),
            "ungranted optional scope alone is a warning: {text}"
        );
    }

    #[test]
    fn permission_manifest_lists_required_and_optional_scopes_events_and_callbacks() {
        let required: Vec<_> = manifest::required_scopes().collect();
        assert!(required.contains(&manifest::SELF_MANAGE_SCOPE));
        assert!(required.contains(&"im:message"));
        assert!(required.contains(&"contact:user.base:readonly"));
        assert!(!required.contains(&manifest::INSTANT_REMINDER_SCOPE));
        let optional: Vec<_> = manifest::SCOPES
            .iter()
            .filter(|scope| scope.optional)
            .map(|scope| scope.name)
            .collect();
        assert_eq!(optional, vec![manifest::INSTANT_REMINDER_SCOPE]);
        assert_eq!(manifest::EVENTS, &[manifest::RECEIVE_MESSAGE_EVENT]);
        assert_eq!(manifest::CALLBACKS, &[manifest::CARD_ACTION_CALLBACK]);
    }

    #[test]
    fn device_flow_addons_are_built_from_the_manifest() {
        let addons = manifest::addons_json();
        assert_eq!(addons["preset"], false);
        let tenant: Vec<_> = addons["scopes"]["tenant"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap())
            .collect();
        assert_eq!(tenant, manifest::required_scopes().collect::<Vec<_>>());
        assert_eq!(
            addons["events"]["items"]["tenant"],
            serde_json::json!(manifest::EVENTS)
        );
        assert_eq!(
            addons["callbacks"]["items"],
            serde_json::json!(manifest::CALLBACKS)
        );
    }

    #[test]
    fn readback_version_events_include_events_and_event_infos() {
        let value = serde_json::json!({
            "data": {
                "app_version": {
                    "status": 1,
                    "ability": {"bot": {}},
                    "events": ["a"],
                    "event_infos": [{"event_type": "b", "event_name": "B"}]
                }
            }
        });
        let info = AppVersionInfo::from_response(&value).unwrap();
        assert!(info.bot_capability);
        assert_eq!(info.events, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn readback_version_treats_missing_or_null_bot_capability_as_absent() {
        for value in [
            serde_json::json!({"data": {"app_version": {"status": 1}}}),
            serde_json::json!({"data": {"app_version": {"status": 1, "ability": {}}}}),
            serde_json::json!({"data": {"app_version": {"status": 1, "ability": {"bot": null}}}}),
            serde_json::json!({"data": {"app_version": {"status": 1, "ability": {"bot": false}}}}),
        ] {
            let info = AppVersionInfo::from_response(&value).unwrap();
            assert!(!info.bot_capability, "{value}");
        }
    }

    #[test]
    fn readback_app_info_reads_callbacks_and_empty_version_ids() {
        let value = serde_json::json!({
            "data": {
                "app": {
                    "online_version_id": "",
                    "unaudit_version_id": "oav_review",
                    "scopes": [{"scope": "im:message"}],
                    "callback_info": {"subscribed_callbacks": ["card.action.trigger"]}
                }
            }
        });
        let info = AppInfo::from_response(&value).unwrap();
        assert_eq!(info.online_version_id, None);
        assert_eq!(info.unaudit_version_id.as_deref(), Some("oav_review"));
        assert_eq!(info.scopes, vec!["im:message".to_string()]);
        assert_eq!(info.callbacks, vec!["card.action.trigger".to_string()]);
    }

    #[tokio::test]
    async fn doctor_reports_online_app_with_a_newer_pending_version() {
        let server = crate::test_http::TestHttpServer::start().await;
        let scopes = manifest_scope_names();
        route_feishu_versioned_state(
            &server,
            app_info_body(&scopes, manifest::CALLBACKS, "oav_online", "oav_new"),
            &[
                ("oav_online", app_version_body(1, manifest::EVENTS)),
                ("oav_new", app_version_body(3, &[])),
            ],
            scope_grants_body(&scopes),
        );
        let checks = feishu_checks_for(&server).await;
        let text = render_doctor(&checks);
        assert!(text.contains("✅ 飞书应用发布:"), "{text}");
        assert!(text.contains("✅ 飞书事件订阅:"), "{text}");
        assert!(text.contains("⚠️ 飞书应用审批:"), "{text}");
        assert!(text.contains("待审批（版本 oav_new）"), "{text}");
        assert!(!text.contains("待审批（版本 oav_online）"), "{text}");
        assert!(
            doctor_ok(&checks),
            "pending update of an online app exits 0: {text}"
        );
        let paths: Vec<_> = server
            .requests()
            .into_iter()
            .map(|request| request.path)
            .collect();
        assert!(
            paths
                .iter()
                .any(|path| path == "/open-apis/application/v6/applications/cli_test/app_versions/oav_online"),
            "{paths:?}"
        );
        assert!(
            paths
                .iter()
                .any(|path| path == "/open-apis/application/v6/applications/cli_test/app_versions/oav_new"),
            "{paths:?}"
        );
    }

    #[tokio::test]
    async fn doctor_reports_online_app_with_a_newer_rejected_version() {
        let server = crate::test_http::TestHttpServer::start().await;
        let scopes = manifest_scope_names();
        route_feishu_versioned_state(
            &server,
            app_info_body(&scopes, manifest::CALLBACKS, "oav_online", "oav_new"),
            &[
                ("oav_online", app_version_body(1, manifest::EVENTS)),
                ("oav_new", app_version_body(2, &[])),
            ],
            scope_grants_body(&scopes),
        );
        let checks = feishu_checks_for(&server).await;
        let text = render_doctor(&checks);
        assert!(text.contains("✅ 飞书应用发布:"), "{text}");
        assert!(text.contains("✅ 飞书事件订阅:"), "{text}");
        assert!(text.contains("❌ 飞书应用审批:"), "{text}");
        assert!(text.contains("被拒绝"), "{text}");
        assert!(text.contains("oav_new"), "{text}");
        assert!(text.contains("cola setup"), "the repair hint names setup: {text}");
        assert!(!text.contains("待审批（版本 oav_online）"), "{text}");
        assert!(!doctor_ok(&checks), "rejected update exits non-zero: {text}");
    }

    #[tokio::test]
    async fn doctor_reports_a_stalled_readback_as_a_named_timeout() {
        let server = crate::test_http::TestHttpServer::start().await;
        route_feishu_token(&server);
        let scopes = manifest_scope_names();
        server.route_delayed(
            "GET",
            "/open-apis/application/v6/applications/cli_test",
            200,
            app_info_body(&scopes, manifest::CALLBACKS, "oav_online", ""),
            std::time::Duration::from_secs(60),
        );
        let mut checks = Box::pin(feishu_checks_for(&server));
        loop {
            if server
                .requests()
                .iter()
                .any(|request| request.path == "/open-apis/application/v6/applications/cli_test")
            {
                break;
            }
            tokio::select! {
                _ = &mut checks => panic!("checks finished before the stalled read-back started"),
                _ = tokio::time::sleep(std::time::Duration::from_millis(5)) => {}
            }
        }
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(11)).await;
        let checks = checks.await;
        let text = render_doctor(&checks);
        assert!(text.contains("❌ 飞书应用读取超时:"), "{text}");
        assert!(text.contains("应用信息"), "{text}");
        assert!(text.contains("10 秒"), "{text}");
        assert!(!text.contains("s3cr3t"), "secret must not be printed: {text}");
        assert!(!text.contains("t-token"), "token must not be printed: {text}");
        assert!(!doctor_ok(&checks), "a stalled read-back exits non-zero: {text}");
    }

    #[tokio::test]
    async fn doctor_reports_pending_approval_scope_grants_as_warnings_not_failures() {
        let server = crate::test_http::TestHttpServer::start().await;
        let scopes = manifest_scope_names();
        let denied = "im:message";
        let granted: Vec<&str> = scopes.iter().copied().filter(|scope| *scope != denied).collect();
        route_feishu_state(
            &server,
            app_info_body(&scopes, manifest::CALLBACKS, "", "oav_review"),
            app_version_body(3, manifest::EVENTS),
            scope_grants_with_denied(&granted, &[denied]),
        );
        let checks = feishu_checks_for(&server).await;
        let text = render_doctor(&checks);
        assert!(text.contains("⚠️ 飞书应用权限:"), "{text}");
        assert!(text.contains("待审批"), "{text}");
        assert!(text.contains("`im:message`"), "{text}");
        assert!(!text.contains("❌ 飞书应用权限:"), "{text}");
        assert!(text.contains("⚠️ 飞书应用审批:"), "{text}");
        assert!(text.contains("待审批（版本 oav_review）"), "{text}");
        assert!(
            doctor_ok(&checks),
            "pending approval with an ungranted configured scope exits 0: {text}"
        );
    }

    #[tokio::test]
    async fn doctor_still_reports_pending_when_the_unaudit_version_is_unreadable() {
        let server = crate::test_http::TestHttpServer::start().await;
        let scopes = manifest_scope_names();
        route_feishu_token(&server);
        server.route(
            "GET",
            "/open-apis/application/v6/applications/cli_test",
            200,
            app_info_body(&scopes, manifest::CALLBACKS, "oav_online", "oav_broken"),
        );
        server.route(
            "GET",
            "/open-apis/application/v6/applications/cli_test/app_versions/oav_online",
            200,
            app_version_body(1, manifest::EVENTS),
        );
        server.route(
            "GET",
            "/open-apis/application/v6/applications/cli_test/app_versions/oav_broken",
            400,
            r#"{"code":211002,"msg":"no such version"}"#,
        );
        server.route(
            "GET",
            "/open-apis/application/v6/scopes",
            200,
            scope_grants_body(&scopes),
        );

        let checks = feishu_checks_for(&server).await;
        let text = render_doctor(&checks);
        assert!(text.contains("❌ 飞书应用读取:"), "{text}");
        assert!(text.contains("应用版本信息"), "{text}");
        assert!(text.contains("211002"), "{text}");
        assert!(text.contains("⚠️ 飞书应用审批:"), "{text}");
        assert!(text.contains("待审批（版本 oav_broken）"), "{text}");
        assert!(!text.contains("❌ 飞书应用审批:"), "{text}");
        assert!(text.contains("✅ 飞书应用发布:"), "{text}");
        assert!(text.contains("✅ 飞书事件订阅:"), "{text}");
        assert!(text.contains("✅ 飞书卡片回调:"), "{text}");
        assert!(!text.contains("s3cr3t"), "{text}");
        assert!(!text.contains("t-token"), "{text}");
        assert!(
            !doctor_ok(&checks),
            "the unreadable version still fails doctor: {text}"
        );
    }

    #[tokio::test]
    async fn doctor_surfaces_pending_approval_when_scope_grants_read_fails() {
        let server = crate::test_http::TestHttpServer::start().await;
        let scopes = manifest_scope_names();
        route_feishu_token(&server);
        server.route(
            "GET",
            "/open-apis/application/v6/applications/cli_test",
            200,
            app_info_body(&scopes, manifest::CALLBACKS, "oav_online", "oav_review"),
        );
        server.route(
            "GET",
            "/open-apis/application/v6/applications/cli_test/app_versions/oav_online",
            200,
            app_version_body(1, manifest::EVENTS),
        );
        server.route(
            "GET",
            "/open-apis/application/v6/applications/cli_test/app_versions/oav_review",
            200,
            app_version_body(3, &[]),
        );
        server.route(
            "GET",
            "/open-apis/application/v6/scopes",
            400,
            r#"{"code":500,"msg":"grants unavailable"}"#,
        );

        let checks = feishu_checks_for(&server).await;
        let text = render_doctor(&checks);
        assert!(text.contains("❌ 飞书应用读取:"), "{text}");
        assert!(text.contains("租户授权状态"), "{text}");
        assert!(text.contains("租户授权状态未知"), "{text}");
        assert!(text.contains("⚠️ 飞书应用权限:"), "{text}");
        assert!(
            !text.contains("未授权"),
            "a failed grants read must not fabricate ungranted scopes: {text}"
        );
        assert!(
            !text.contains("缺少必需权限"),
            "a failed grants read must not claim configured scopes are missing: {text}"
        );
        assert!(text.contains("⚠️ 飞书应用审批:"), "{text}");
        assert!(text.contains("待审批（版本 oav_review）"), "{text}");
        assert!(!text.contains("❌ 飞书应用审批:"), "{text}");
        assert!(text.contains("✅ 飞书应用发布:"), "{text}");
        assert!(text.contains("✅ 飞书卡片回调:"), "{text}");
        assert!(!text.contains("s3cr3t"), "{text}");
        assert!(!text.contains("t-token"), "{text}");
        assert!(
            !doctor_ok(&checks),
            "the grants read failure still fails doctor closed: {text}"
        );
    }

    #[tokio::test]
    async fn doctor_does_not_report_missing_items_when_the_online_version_read_fails() {
        let server = crate::test_http::TestHttpServer::start().await;
        let scopes = manifest_scope_names();
        route_feishu_token(&server);
        server.route(
            "GET",
            "/open-apis/application/v6/applications/cli_test",
            200,
            app_info_body(&scopes, manifest::CALLBACKS, "oav_online", ""),
        );
        server.route(
            "GET",
            "/open-apis/application/v6/applications/cli_test/app_versions/oav_online",
            500,
            r#"{"code":500,"msg":"version unavailable"}"#,
        );
        server.route(
            "GET",
            "/open-apis/application/v6/scopes",
            200,
            scope_grants_body(&scopes),
        );

        let checks = feishu_checks_for(&server).await;
        let text = render_doctor(&checks);
        assert!(text.contains("❌ 飞书应用读取:"), "{text}");
        assert!(text.contains("应用版本信息"), "{text}");
        assert!(text.contains("⚠️ 飞书事件订阅:"), "{text}");
        assert!(text.contains("⚠️ 飞书机器人能力:"), "{text}");
        assert!(text.contains("⚠️ 飞书应用发布:"), "{text}");
        assert!(text.contains("无法确认是否已发布"), "{text}");
        assert!(text.contains("状态未知"), "{text}");
        assert!(text.contains("✅ 飞书应用权限:"), "{text}");
        assert!(text.contains("✅ 飞书卡片回调:"), "{text}");
        assert!(
            !text.contains("缺少事件订阅"),
            "an unreadable version must not fabricate missing events: {text}"
        );
        assert!(
            !text.contains("未找到应用版本"),
            "an unreadable version must not read as absent: {text}"
        );
        assert!(
            !text.contains("缺少机器人能力") && !text.contains("未开启机器人能力"),
            "an unreadable version must not fabricate missing bot capability: {text}"
        );
        assert!(
            !text.contains("未发布"),
            "an unreadable online version must not fabricate a not-published conclusion: {text}"
        );
        assert!(!text.contains("s3cr3t"), "{text}");
        assert!(!text.contains("t-token"), "{text}");
        assert!(
            !doctor_ok(&checks),
            "the unreadable version still fails doctor closed: {text}"
        );
    }

    #[test]
    fn opencode_absent_service_is_a_hint_when_startable_and_fails_otherwise() {
        let startable = crate::preflight::opencode_server_check(None, config::ServerStartPolicy::Auto, true);
        assert_eq!(startable.status, CheckStatus::Warn, "{startable:?}");
        assert!(startable.detail.contains("提示"), "{}", startable.detail);
        assert!(
            doctor_ok(std::slice::from_ref(&startable)),
            "a hint warning does not block readiness"
        );

        let attach_only =
            crate::preflight::opencode_server_check(None, config::ServerStartPolicy::Never, true);
        assert_eq!(attach_only.status, CheckStatus::Fail, "{attach_only:?}");
        assert!(
            attach_only.detail.contains("attach-only"),
            "{}",
            attach_only.detail
        );

        let no_binary = crate::preflight::opencode_server_check(None, config::ServerStartPolicy::Auto, false);
        assert_eq!(no_binary.status, CheckStatus::Fail, "{no_binary:?}");
        assert!(no_binary.detail.contains("`opencode`"), "{}", no_binary.detail);

        let failed_attach = ServerStatus {
            url: "http://localhost:4096".into(),
            pid: 7,
            generation: None,
            evidence: "probe timed out".into(),
            other_servers: Vec::new(),
        };
        let failed = crate::preflight::opencode_server_check(
            Some(&failed_attach),
            config::ServerStartPolicy::Auto,
            true,
        );
        assert_eq!(failed.status, CheckStatus::Fail, "{failed:?}");
        assert!(failed.detail.contains("世代未知"), "{}", failed.detail);
    }

    #[test]
    fn codex_absent_daemon_is_a_hint_when_startable_but_fails_without_binary_or_attach_only() {
        let report = codex_report(ClientState::Absent, Vec::new());
        let startable =
            codex_client_checks(Some(&report), None, config::ServerStartPolicy::Auto, false, true);
        assert!(doctor_ok(&startable), "{startable:?}");
        for label in ["Codex daemon", "Codex 连接"] {
            let check = startable
                .iter()
                .find(|check| check.label == label)
                .expect("the hint row");
            assert_eq!(check.status, CheckStatus::Warn, "{label}: {check:?}");
        }
        assert!(
            startable.iter().all(|check| check.label != "Codex 回合"),
            "setup omits the doctor-only turn row: {startable:?}"
        );

        let mut no_binary = report.clone();
        no_binary.client_binary = None;
        let missing_binary = codex_client_checks(
            Some(&no_binary),
            None,
            config::ServerStartPolicy::Auto,
            false,
            true,
        );
        assert!(!doctor_ok(&missing_binary), "{missing_binary:?}");
        let binary = missing_binary
            .iter()
            .find(|check| check.label == "Codex 二进制")
            .expect("the binary row");
        assert_eq!(binary.status, CheckStatus::Fail, "{binary:?}");

        let attach_only =
            codex_client_checks(Some(&report), None, config::ServerStartPolicy::Never, false, true);
        assert!(!doctor_ok(&attach_only), "{attach_only:?}");
    }

    #[tokio::test]
    async fn a_blocked_windows_start_does_not_treat_an_absent_daemon_as_startable() {
        let mut mock = crate::bridge::test_support::MockBackend::new(Vec::new());
        mock.client_report = Some(codex_report(ClientState::Absent, Vec::new()));
        let preconditions = windows_preconditions(
            Elevation::Unknown("token query failed".into()),
            Breakaway::Allowed,
            fitting_socket(),
        );
        let checks = codex_checks(
            Some(&mock),
            false,
            false,
            Some(&preconditions),
            config::ServerStartPolicy::Auto,
        )
        .await;
        assert!(!doctor_ok(&checks), "{checks:?}");
        let daemon = checks
            .iter()
            .find(|check| check.label == "Codex daemon")
            .expect("daemon row");
        assert_eq!(daemon.status, CheckStatus::Fail, "{daemon:?}");
        assert!(daemon.detail.contains("前置条件"), "{}", daemon.detail);
    }

    #[tokio::test]
    async fn local_preflight_lists_configured_clients_and_marks_the_implicit_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cola.toml");
        std::fs::write(
            &path,
            "[feishu]\napp_id = \"a\"\napp_secret = \"b\"\n\n[clients.ada]\nkind = \"codex\"\n",
        )
        .unwrap();
        let state = ConfigState::from_path(&path);
        let mut mock = crate::bridge::test_support::MockBackend::new(Vec::new());
        mock.attachment = Some(crate::backend::lifecycle::AttachmentStatus {
            url: "http://localhost:4096".into(),
            pid: 5,
            generation: Some("v2".into()),
            evidence: String::new(),
            other_servers: Vec::new(),
        });

        let report = crate::preflight::local_preflight(&state, Some(&mock), false, false).await;

        assert!(report.ready, "{report:?}");
        assert_eq!(report.active_client.as_deref(), Some("default"));
        assert_eq!(report.clients.len(), 2, "{:?}", report.clients);
        let default = report
            .clients
            .iter()
            .find(|client| client.id == "default")
            .unwrap();
        assert!(default.active, "the implicit default is the active client");
        assert_eq!(default.kind, "opencode");
        assert_eq!(default.endpoint, "http://localhost:4096");
        let ada = report.clients.iter().find(|client| client.id == "ada").unwrap();
        assert!(!ada.active, "the inactive configured client stays listed");
        assert_eq!(ada.kind, "codex");
        assert!(
            ada.endpoint.contains("app-server-control"),
            "the configured endpoint is listed: {}",
            ada.endpoint
        );
        let rendered = crate::preflight::render_preflight(&report);
        assert!(rendered.contains("http://localhost:4096"), "{rendered}");
        assert!(
            report.checks.iter().all(|check| !check.label.contains("Codex")),
            "inactive client details are not probed: {:?}",
            report.checks
        );
    }

    #[tokio::test]
    async fn target_preflight_reports_the_target_client_and_accepts_a_non_blocking_warning() {
        let cfg: Config = toml::from_str(
            r#"
[feishu]
app_id = "a"
app_secret = "b"

[opencode]
url = "http://localhost:1111"

[clients.ada]
kind = "opencode"
url = "http://localhost:2222"
start_server = "auto"

[bridge]
default_client = "ada"
"#,
        )
        .unwrap();
        let mut mock = crate::bridge::test_support::MockBackend::new(Vec::new());
        mock.attachment = Some(crate::backend::lifecycle::AttachmentStatus {
            url: "http://localhost:2222".into(),
            pid: 5,
            generation: Some("v2".into()),
            evidence: String::new(),
            other_servers: vec![crate::backend::lifecycle::OtherServer {
                url: "http://localhost:4096".into(),
                pid: 7,
            }],
        });

        let report = crate::preflight::preflight_for_target(&cfg, "ada", Some(&mock), false, false).await;

        assert!(report.ready, "warnings do not block readiness: {report:?}");
        assert_eq!(report.active_client.as_deref(), Some("ada"));
        let active = report
            .checks
            .iter()
            .find(|check| check.label == "Agent 客户端")
            .expect("the active-client row");
        assert_eq!(active.status, CheckStatus::Pass, "{active:?}");
        assert!(active.detail.contains("ada"), "{}", active.detail);
        let multiple = report
            .checks
            .iter()
            .find(|check| check.label == "多个默认存储服务器")
            .expect("the warning row");
        assert_eq!(multiple.status, CheckStatus::Warn, "{multiple:?}");
        let ada = report.clients.iter().find(|client| client.id == "ada").unwrap();
        assert!(ada.active, "{:?}", report.clients);
        let default = report
            .clients
            .iter()
            .find(|client| client.id == "default")
            .unwrap();
        assert!(!default.active, "{:?}", report.clients);
        assert!(
            report.checks.iter().all(|check| check.label != "Codex 安装画像"),
            "target preflight omits the top-level installation row: {:?}",
            report.checks
        );
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn target_preflight_allows_a_startable_absent_codex_target_as_a_hint() {
        let cfg: Config = toml::from_str(
            r#"
[feishu]
app_id = "a"
app_secret = "b"

[clients.ada]
kind = "codex"
start_server = "auto"

[bridge]
default_client = "ada"
"#,
        )
        .unwrap();
        let mut mock = crate::bridge::test_support::MockBackend::new(Vec::new());
        mock.client_report = Some(codex_report(ClientState::Absent, Vec::new()));

        let report = crate::preflight::preflight_for_target(&cfg, "ada", Some(&mock), false, false).await;

        assert!(report.ready, "a startable absent service is a hint: {report:?}");
        assert_eq!(report.active_client.as_deref(), Some("ada"));
        let daemon = report
            .checks
            .iter()
            .find(|check| check.label == "Codex daemon")
            .expect("the daemon row");
        assert_eq!(daemon.status, CheckStatus::Warn, "{daemon:?}");
        assert!(daemon.detail.contains("提示"), "{}", daemon.detail);
        let connection = report
            .checks
            .iter()
            .find(|check| check.label == "Codex 连接")
            .expect("the connection row");
        assert_eq!(connection.status, CheckStatus::Warn, "{connection:?}");
        assert!(
            report
                .checks
                .iter()
                .all(|check| check.status != CheckStatus::Fail),
            "{report:?}"
        );
    }

    #[tokio::test]
    async fn target_preflight_surfaces_a_failed_target_check_with_label_and_detail() {
        let cfg: Config = toml::from_str(
            r#"
[feishu]
app_id = "a"
app_secret = "b"

[clients.ada]
kind = "opencode"

[bridge]
default_client = "ada"
"#,
        )
        .unwrap();
        let mut mock = crate::bridge::test_support::MockBackend::new(Vec::new());
        mock.attachment_error = Some("process table unavailable".into());

        let report = crate::preflight::preflight_for_target(&cfg, "ada", Some(&mock), false, false).await;

        assert!(!report.ready, "a failed check must refuse: {report:?}");
        assert_eq!(report.active_client.as_deref(), Some("ada"));
        let server = report
            .checks
            .iter()
            .find(|check| check.label == "共享 OpenCode 服务器")
            .expect("the failing row");
        assert_eq!(server.status, CheckStatus::Fail, "{server:?}");
        assert!(
            server.detail.contains("process table unavailable"),
            "the failure detail is available for replies: {}",
            server.detail
        );
    }

    #[tokio::test]
    async fn target_preflight_refuses_an_unknown_or_mismatched_target() {
        let unknown: Config = toml::from_str(
            r#"
[feishu]
app_id = "a"
app_secret = "b"

[bridge]
default_client = "ghost"
"#,
        )
        .unwrap();
        let report = crate::preflight::preflight_for_target(&unknown, "ghost", None, false, false).await;
        assert!(!report.ready, "{report:?}");
        assert_eq!(report.active_client.as_deref(), Some("ghost"));
        let active = report
            .checks
            .iter()
            .find(|check| check.label == "Agent 客户端")
            .expect("the active-client row");
        assert_eq!(active.status, CheckStatus::Fail, "{active:?}");
        assert!(
            active.detail.contains("bridge.default_client"),
            "{}",
            active.detail
        );

        let cfg: Config = toml::from_str(
            r#"
[feishu]
app_id = "a"
app_secret = "b"

[clients.ada]
kind = "opencode"

[bridge]
default_client = "ada"
"#,
        )
        .unwrap();
        let report = crate::preflight::preflight_for_target(&cfg, "bob", None, false, false).await;
        assert!(!report.ready, "{report:?}");
        assert_eq!(report.active_client.as_deref(), Some("bob"));
        let active = report
            .checks
            .iter()
            .find(|check| check.label == "Agent 客户端")
            .expect("the active-client row");
        assert_eq!(active.status, CheckStatus::Fail, "{active:?}");
        assert!(
            active.detail.contains("ada") && active.detail.contains("bob"),
            "the mismatch names both the candidate and target: {}",
            active.detail
        );
    }

    #[tokio::test]
    async fn local_preflight_fails_a_broken_active_client_with_a_config_validate_pointer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cola.toml");
        std::fs::write(
            &path,
            "[feishu]\napp_id = \"a\"\napp_secret = \"b\"\n\n[bridge]\ndefault_client = \"ghost\"\n",
        )
        .unwrap();
        let state = ConfigState::from_path(&path);
        let report = crate::preflight::local_preflight(&state, None, false, false).await;

        assert!(
            !report.ready,
            "an unresolved active client must not be ready: {report:?}"
        );
        let active = report
            .checks
            .iter()
            .find(|check| check.label == "Agent 客户端")
            .expect("the active-client row");
        assert_eq!(active.status, CheckStatus::Fail, "{active:?}");
        assert!(
            active.detail.contains("cola config validate"),
            "{}",
            active.detail
        );
        assert!(
            active
                .detail
                .contains("https://github.com/SXongin/cola/blob/main/docs/ai-setup.md"),
            "{}",
            active.detail
        );
    }

    #[tokio::test]
    async fn opencode_discovery_failure_is_not_ready() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cola.toml");
        std::fs::write(&path, "[feishu]\napp_id = \"a\"\napp_secret = \"b\"\n").unwrap();
        let state = ConfigState::from_path(&path);
        let mut mock = crate::bridge::test_support::MockBackend::new(Vec::new());
        mock.attachment_error = Some("process table unavailable".into());

        let report = crate::preflight::local_preflight(&state, Some(&mock), false, false).await;

        assert!(
            !report.ready,
            "a process discovery failure must not read as an absent, startable server: {report:?}"
        );
        let server = report
            .checks
            .iter()
            .find(|check| check.label == "共享 OpenCode 服务器")
            .expect("the server row");
        assert_eq!(server.status, CheckStatus::Fail, "{server:?}");
        assert!(server.detail.contains("进程表"), "{}", server.detail);
        assert!(
            server.detail.contains("process table unavailable"),
            "{}",
            server.detail
        );
        let multi = report
            .checks
            .iter()
            .find(|check| check.label == "多个默认存储服务器")
            .expect("the multi-server row");
        assert_eq!(multi.status, CheckStatus::Warn, "{multi:?}");
        assert!(multi.detail.contains("无法确认"), "{}", multi.detail);
    }

    #[tokio::test]
    async fn local_preflight_setup_mode_never_calls_probe_turn() {
        let mut mock = crate::bridge::test_support::MockBackend::new(Vec::new());
        mock.client_report = Some(codex_report(ClientState::Attached, vec![attached_user(77)]));
        mock.turn_probe = Some(TurnProbe::Failed {
            detail: "the setup preflight must not spend a turn".into(),
        });

        let checks =
            crate::preflight::codex_checks(Some(&mock), false, false, None, config::ServerStartPolicy::Auto)
                .await;

        assert!(
            doctor_ok(&checks),
            "setup mode must not fail on a turn probe: {checks:?}"
        );
        assert!(
            checks
                .iter()
                .all(|check| !check.detail.contains("must not spend")),
            "setup must never call probe_turn: {checks:?}"
        );
        assert!(
            checks.iter().all(|check| check.label != "Codex 回合"),
            "setup omits the turn row: {checks:?}"
        );
        assert_eq!(
            mock.turn_probe_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "probe_turn itself must not be called"
        );
    }

    #[tokio::test]
    async fn configured_client_endpoint_redacts_credentials_and_query_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cola.toml");
        std::fs::write(
            &path,
            "[feishu]\napp_id = \"a\"\napp_secret = \"b\"\n[opencode]\nurl = \"http://user:secret@localhost:4096/api/token/path-secret?token=s3cr3t#frag\"\n",
        )
        .unwrap();
        let state = ConfigState::from_path(&path);
        let report = crate::preflight::local_preflight(&state, None, false, false).await;
        let endpoint = report.clients[0].endpoint.clone();
        assert!(endpoint.contains("localhost:4096"), "{endpoint}");
        for leak in ["secret", "user", "token", "s3cr3t", "frag", "path-secret", "api"] {
            assert!(!endpoint.contains(leak), "{leak} leaked in {endpoint}");
        }
        let rendered = crate::preflight::render_preflight(&report);
        assert!(!rendered.contains("s3cr3t"), "{rendered}");
    }

    #[test]
    fn doctor_json_carries_ready_local_agent_and_checks() {
        let report = DoctorReport {
            checks: vec![Check::pass("配置文件", "ok")],
            local_agent: crate::preflight::PreflightReport {
                ready: true,
                active_client: Some("default".into()),
                clients: vec![crate::preflight::ConfiguredClient {
                    id: "default".into(),
                    kind: "opencode".into(),
                    endpoint: "http://localhost:4096".into(),
                    active: true,
                }],
                checks: vec![Check::pass("Agent 客户端", "ok")],
            },
        };
        let value = doctor_json_value(&report);
        assert_eq!(value["ready"], true);
        assert_eq!(value["local_agent"]["ready"], true);
        assert_eq!(
            value["local_agent"]["clients"][0]["endpoint"],
            "http://localhost:4096"
        );
        assert_eq!(value["checks"][0]["label"], "配置文件");
    }

    #[test]
    fn a_stale_node_repl_and_plugin_mcp_command_warn_with_paths_and_remedy() {
        let home = tempfile::tempdir().unwrap();
        let missing_repl = home
            .path()
            .join("old-runtime/node_repl/node")
            .display()
            .to_string();
        let missing_cua = home
            .path()
            .join("old-runtime/cua_node/node")
            .display()
            .to_string();
        std::fs::write(
            home.path().join("config.toml"),
            format!(
                "[mcp_servers.node_repl]\ncommand = {:?}\n\n[mcp_servers.other]\ncommand = \"node\"\n",
                missing_repl
            ),
        )
        .unwrap();
        let plugin = home
            .path()
            .join("plugins/cache/openai-bundled/unified-computer-use/1.0.0");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(
            plugin.join(".mcp.json"),
            serde_json::json!({
                "mcpServers": {
                    "cua_repl": { "command": missing_cua, "args": [] }
                }
            })
            .to_string(),
        )
        .unwrap();

        let check = stale_mcp_path_check(home.path());
        assert_eq!(check.status, CheckStatus::Warn, "{check:?}");
        assert!(check.detail.contains(&missing_repl), "{}", check.detail);
        assert!(check.detail.contains(&missing_cua), "{}", check.detail);
        assert!(check.detail.contains("node_repl"), "{}", check.detail);
        assert!(check.detail.contains("cua_repl"), "{}", check.detail);
        assert!(check.detail.contains("ChatGPT Desktop"), "{}", check.detail);
        assert!(check.detail.contains("重启"), "{}", check.detail);
        assert!(
            doctor_ok(std::slice::from_ref(&check)),
            "a stale path is a warning, not a doctor failure"
        );
    }

    #[test]
    fn existing_mcp_command_paths_pass_the_doctor_check() {
        let home = tempfile::tempdir().unwrap();
        let repl_bin = home.path().join("current/node_repl/node");
        std::fs::create_dir_all(repl_bin.parent().unwrap()).unwrap();
        std::fs::write(&repl_bin, b"fixture").unwrap();
        let cua_bin = home.path().join("current/cua_node/node");
        std::fs::create_dir_all(cua_bin.parent().unwrap()).unwrap();
        std::fs::write(&cua_bin, b"fixture").unwrap();
        std::fs::write(
            home.path().join("config.toml"),
            format!(
                "[mcp_servers.node_repl]\ncommand = {:?}\n\n[mcp_servers.other]\ncommand = \"node\"\n",
                repl_bin.display().to_string()
            ),
        )
        .unwrap();
        let plugin = home
            .path()
            .join("plugins/cache/openai-bundled/unified-computer-use/1.0.0");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(
            plugin.join(".mcp.json"),
            serde_json::json!({
                "mcpServers": {
                    "cua_repl": { "command": cua_bin.display().to_string() },
                    "bare": { "command": "python3" }
                }
            })
            .to_string(),
        )
        .unwrap();

        let check = stale_mcp_path_check(home.path());
        assert_eq!(check.status, CheckStatus::Pass, "{check:?}");
    }

    #[test]
    fn a_bare_command_name_is_not_treated_as_a_stale_path() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("config.toml"),
            "[mcp_servers.node_repl]\ncommand = \"node\"\n",
        )
        .unwrap();
        let check = stale_mcp_path_check(home.path());
        assert_eq!(check.status, CheckStatus::Pass, "{check:?}");
    }

    #[test]
    fn malformed_plugin_mcp_json_warns_instead_of_passing() {
        let home = tempfile::tempdir().unwrap();
        let plugin = home
            .path()
            .join("plugins")
            .join("cache")
            .join("openai-bundled")
            .join("unified-computer-use")
            .join("1.0.0");
        std::fs::create_dir_all(&plugin).unwrap();
        let path = plugin.join(".mcp.json");
        std::fs::write(&path, "{").unwrap();
        let check = stale_mcp_path_check(home.path());
        assert_eq!(check.status, CheckStatus::Warn, "{check:?}");
        assert!(
            check.detail.contains(&path.display().to_string()),
            "{}",
            check.detail
        );
        assert!(check.detail.contains("无法解析"), "{}", check.detail);
    }

    #[test]
    fn malformed_codex_config_toml_warns_instead_of_passing() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("config.toml");
        std::fs::write(&path, "[mcp_servers.node_repl\n").unwrap();
        let check = stale_mcp_path_check(home.path());
        assert_eq!(check.status, CheckStatus::Warn, "{check:?}");
        assert!(
            check.detail.contains(&path.display().to_string()),
            "{}",
            check.detail
        );
        assert!(check.detail.contains("无法解析"), "{}", check.detail);
    }

    #[test]
    fn an_unreadable_plugins_path_warns_instead_of_passing() {
        let home = tempfile::tempdir().unwrap();
        let plugins = home.path().join("plugins");
        std::fs::write(&plugins, b"not a directory").unwrap();
        let check = stale_mcp_path_check(home.path());
        assert_eq!(check.status, CheckStatus::Warn, "{check:?}");
        assert!(
            check.detail.contains(&plugins.display().to_string()),
            "{}",
            check.detail
        );
        assert!(check.detail.contains("无法读取"), "{}", check.detail);
    }

    #[test]
    fn a_plugin_mcp_json_after_five_hundred_files_is_still_scanned() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("plugins/cache/debug");
        for index in 0..513 {
            let dir = root.join(format!("p-{index:03}/1.0.0"));
            std::fs::create_dir_all(&dir).unwrap();
            let body = if index == 512 {
                serde_json::json!({
                    "mcpServers": {
                        "late": { "command": home.path().join("missing-late/node").display().to_string() }
                    }
                })
            } else {
                serde_json::json!({"mcpServers": {}})
            };
            std::fs::write(dir.join(".mcp.json"), body.to_string()).unwrap();
        }
        let check = stale_mcp_path_check(home.path());
        assert_eq!(check.status, CheckStatus::Warn, "{check:?}");
        assert!(
            check
                .detail
                .contains(&home.path().join("missing-late/node").display().to_string()),
            "{}",
            check.detail
        );
        assert!(check.detail.contains("late"), "{}", check.detail);
    }

    #[test]
    fn an_inactive_older_plugin_version_is_not_reported() {
        let home = tempfile::tempdir().unwrap();
        let plugin = home.path().join("plugins/cache/debug/demo");
        for (version, command) in [
            (
                "1.0.0",
                home.path().join("missing-old/node").display().to_string(),
            ),
            ("2.0.0", "node".to_string()),
        ] {
            let dir = plugin.join(version);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join(".mcp.json"),
                serde_json::json!({"mcpServers": {"demo": {"command": command}}}).to_string(),
            )
            .unwrap();
        }
        let check = stale_mcp_path_check(home.path());
        assert_eq!(check.status, CheckStatus::Pass, "{check:?}");
    }

    #[test]
    fn the_local_plugin_version_wins_over_a_higher_semver_directory() {
        let home = tempfile::tempdir().unwrap();
        let plugin = home.path().join("plugins/cache/debug/demo");
        for (version, command) in [
            ("local", "node".to_string()),
            (
                "9.0.0",
                home.path().join("missing-nine/node").display().to_string(),
            ),
        ] {
            let dir = plugin.join(version);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join(".mcp.json"),
                serde_json::json!({"mcpServers": {"demo": {"command": command}}}).to_string(),
            )
            .unwrap();
        }
        let check = stale_mcp_path_check(home.path());
        assert_eq!(check.status, CheckStatus::Pass, "{check:?}");
    }

    #[test]
    fn node_modules_inside_a_plugin_cache_is_not_a_depth_warning() {
        let home = tempfile::tempdir().unwrap();
        let plugin = home
            .path()
            .join("plugins/cache/openai-bundled/browser/26.1215.22330");
        std::fs::create_dir_all(plugin.join("node_modules/a/b/c/d/e/f/g/h/i")).unwrap();
        std::fs::write(
            plugin.join(".mcp.json"),
            r#"{"mcpServers":{"ok":{"command":"node"}}}"#,
        )
        .unwrap();
        let check = stale_mcp_path_check(home.path());
        assert_eq!(check.status, CheckStatus::Pass, "{check:?}");
    }

    fn active_client(body: &str) -> config::ActiveClient {
        let cfg: Config = toml::from_str(&format!(
            "[feishu]\napp_id = \"cli_test\"\napp_secret = \"secret\"\n{body}"
        ))
        .unwrap();
        cfg.active_client().unwrap()
    }

    fn doctor_state(body: &str) -> (tempfile::TempDir, PathBuf, ConfigState) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cola.toml");
        std::fs::write(
            &path,
            format!("[feishu]\napp_id = \"cli_test\"\napp_secret = \"secret\"\n{body}"),
        )
        .unwrap();
        let state = ConfigState::from_path(&path);
        (dir, path, state)
    }

    fn empty_preflight() -> crate::preflight::PreflightReport {
        crate::preflight::PreflightReport {
            ready: true,
            active_client: None,
            clients: Vec::new(),
            checks: Vec::new(),
        }
    }

    #[test]
    fn doctor_adds_the_mcp_path_row_for_an_active_codex_client() {
        let home = tempfile::tempdir().unwrap();
        let missing = home.path().join("missing/node_repl/node").display().to_string();
        std::fs::write(
            home.path().join("config.toml"),
            format!("[mcp_servers.node_repl]\ncommand = {missing:?}\n"),
        )
        .unwrap();
        let (_dir, path, state) =
            doctor_state("[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\n");
        let log_path = path.with_file_name("cola.log");
        let environment = crate::codex::discovery::Environment::at_home(home.path().to_path_buf());

        let report = doctor_checks(
            &state,
            &log_path,
            Vec::new(),
            empty_preflight(),
            crate::codex::computer_use::ComputerUsePlatform::Windows,
            || Ok(environment),
        );

        let check = report
            .checks
            .iter()
            .find(|check| check.label == "Codex MCP 路径")
            .expect("the MCP path row");
        assert_eq!(check.status, CheckStatus::Warn, "{check:?}");
        assert!(check.detail.contains(&missing), "{}", check.detail);
    }

    #[test]
    fn doctor_skips_codex_rows_for_an_opencode_client_without_resolving_the_environment() {
        let (_dir, path, state) = doctor_state("[bridge]\ndefault_client = \"default\"\n");
        assert_eq!(
            state.active_client().map(|active| active.kind),
            Some(config::ClientKind::Opencode)
        );

        let log_path = path.with_file_name("cola.log");
        let report = doctor_checks(
            &state,
            &log_path,
            Vec::new(),
            empty_preflight(),
            crate::codex::computer_use::ComputerUsePlatform::Windows,
            || panic!("an OpenCode client must not resolve the Codex environment"),
        );

        assert!(
            report
                .checks
                .iter()
                .all(|check| !check.label.starts_with("Codex")),
            "OpenCode gets no Codex rows: {:?}",
            report.checks
        );
    }

    #[test]
    fn doctor_routes_codex_environment_errors_to_the_environment_error_row() {
        use crate::codex::computer_use::CHECK_LABEL;

        let (_dir, path, state) = doctor_state(
            "[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\ncomputer_use = true\n",
        );
        let log_path = path.with_file_name("cola.log");
        let report = doctor_checks(
            &state,
            &log_path,
            Vec::new(),
            empty_preflight(),
            crate::codex::computer_use::ComputerUsePlatform::Windows,
            || {
                Err(crate::codex::error::CodexError::Endpoint(
                    "relative CODEX_HOME".into(),
                ))
            },
        );

        let check = report
            .checks
            .iter()
            .find(|check| check.label == CHECK_LABEL)
            .expect("the environment-error row");
        assert_eq!(check.status, CheckStatus::Fail, "{check:?}");
        assert!(check.detail.contains("relative CODEX_HOME"), "{}", check.detail);
        assert!(
            report.checks.iter().all(|check| check.label != "Codex MCP 路径"),
            "an unresolved environment reports no MCP path row: {:?}",
            report.checks
        );
    }

    fn computer_use_environment(
        root: &Path,
        package_runtime: bool,
    ) -> (crate::codex::discovery::Environment, PathBuf, PathBuf) {
        let home = root.join("codex-home");
        let location = root.join("WindowsApps/OpenAI.Codex_26.1215.5372.0");
        let resources = location.join("app/resources");
        let bundle = resources.join("codex.exe");
        if let Some(parent) = bundle.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&bundle, "fixture").unwrap();
        if package_runtime {
            let runtime = resources.join("cua_node");
            std::fs::create_dir_all(runtime.join("bin")).unwrap();
            std::fs::write(runtime.join("bin/node_repl.exe"), "fixture").unwrap();
            std::fs::write(runtime.join("bin/node.exe"), "fixture").unwrap();
            std::fs::write(runtime.join("manifest.json"), r#"{"version":"0aae13209fef2fdd"}"#).unwrap();
            let plugin = resources.join("plugins/openai-bundled/plugins/unified-computer-use");
            std::fs::create_dir_all(&plugin).unwrap();
            std::fs::write(plugin.join("plugin.json"), r#"{"version":"26.1215.41732"}"#).unwrap();
        }
        let desktop = crate::codex::installation::DesktopInstallation {
            installed: true,
            package_version: Some("26.1215.5372.0".into()),
            install_location: Some(location),
            bundled_path: Some(bundle.clone()),
            bundled_binary: Some(bundle),
            bundled_version: Some("0.179.0".into()),
            ..Default::default()
        };
        (
            crate::codex::discovery::Environment::at_home(home).with_desktop(desktop),
            resources.join("cua_node"),
            resources.join("codex.exe"),
        )
    }

    /// #1468: the Codex-only doctor row reports the resolved runtime/bundle
    /// path and version, and disabled-with-runtime-present is informational.
    #[test]
    fn doctor_reports_codex_computer_use_paths_version_and_disabled_info() {
        use crate::codex::computer_use::{CHECK_LABEL, ComputerUsePlatform};

        let root = tempfile::tempdir().unwrap();
        let active = active_client("[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\n");
        let (environment, runtime, bundle) = computer_use_environment(root.path(), true);
        let checks = codex_diagnostic_checks(Some(&active), Some(&environment), ComputerUsePlatform::Windows);
        let check = checks
            .iter()
            .find(|check| check.label == CHECK_LABEL)
            .expect("the Computer Use row");
        assert_eq!(check.status, CheckStatus::Pass, "{check:?}");
        assert!(check.detail.contains("未启用"), "{}", check.detail);
        assert!(check.detail.contains("computer_use = false"), "{}", check.detail);
        assert!(
            check.detail.contains(&runtime.display().to_string()),
            "names the runtime path: {}",
            check.detail
        );
        assert!(
            check.detail.contains(&bundle.display().to_string()),
            "names the bundle path: {}",
            check.detail
        );
        assert!(check.detail.contains("0aae13209fef2fdd"), "{}", check.detail);
        assert!(check.detail.contains("0.179.0"), "{}", check.detail);
        assert!(check.detail.contains("package-only-minimal"), "{}", check.detail);
        assert!(doctor_ok(&checks), "disabled is informational: {checks:?}");
    }

    /// #1468: enabled with a missing runtime fails with the checked path and
    /// an actionable remedy.
    #[test]
    fn doctor_fails_enabled_codex_computer_use_with_missing_path_and_remedy() {
        use crate::codex::computer_use::{CHECK_LABEL, ComputerUsePlatform};

        let root = tempfile::tempdir().unwrap();
        let active = active_client(
            "[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\ncomputer_use = true\n",
        );
        let (environment, runtime, _bundle) = computer_use_environment(root.path(), false);
        let checks = codex_diagnostic_checks(Some(&active), Some(&environment), ComputerUsePlatform::Windows);
        let check = checks
            .iter()
            .find(|check| check.label == CHECK_LABEL)
            .expect("the Computer Use row");
        assert_eq!(check.status, CheckStatus::Fail, "{check:?}");
        assert!(check.detail.contains("已启用"), "{}", check.detail);
        assert!(check.detail.contains("computer_use = true"), "{}", check.detail);
        assert!(
            check.detail.contains(&runtime.display().to_string()),
            "names the checked path: {}",
            check.detail
        );
        assert!(
            check.detail.contains("package-runtime-missing"),
            "{}",
            check.detail
        );
        assert!(
            check.detail.contains("ChatGPT Desktop") && check.detail.contains("修复"),
            "names the remedy: {}",
            check.detail
        );
        assert!(!doctor_ok(&checks), "enabled missing runtime must fail");
    }

    #[test]
    fn doctor_reports_enabled_codex_computer_use_with_rich_cache_and_notify_side_effect() {
        use crate::codex::computer_use::{CHECK_LABEL, ComputerUsePlatform};

        let root = tempfile::tempdir().unwrap();
        let active = active_client(
            "[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\ncomputer_use = true\n",
        );
        let (environment, _runtime, bundle) = computer_use_environment(root.path(), false);
        let cache_runtime = root.path().join("cached/cua_node");
        std::fs::create_dir_all(cache_runtime.join("bin")).unwrap();
        std::fs::write(cache_runtime.join("bin/node_repl.exe"), "fixture").unwrap();
        std::fs::write(cache_runtime.join("bin/node.exe"), "fixture").unwrap();
        let entry = environment
            .home
            .join("plugins/cache/openai-bundled/unified-computer-use/26.1215.41732");
        std::fs::create_dir_all(&entry).unwrap();
        std::fs::write(
            entry.join(".mcp.json"),
            serde_json::json!({
                "mcpServers": {
                    "cua_repl": {
                        "command": cache_runtime.join("bin/node_repl.exe").display().to_string(),
                        "env": {
                            "NODE_REPL_TOOL_OVERRIDES": "{}",
                            "CUA_REPL_INSTRUCTIONS": "Use CUA",
                            "SKY_CUA_NATIVE_PIPE": "pipe"
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let checks = codex_diagnostic_checks(Some(&active), Some(&environment), ComputerUsePlatform::Windows);
        let check = checks
            .iter()
            .find(|check| check.label == CHECK_LABEL)
            .expect("the Computer Use row");
        assert_eq!(check.status, CheckStatus::Pass, "{check:?}");
        assert!(check.detail.contains("已启用"), "{}", check.detail);
        assert!(check.detail.contains("desktop-cache-rich"), "{}", check.detail);
        assert!(check.detail.contains("26.1215.41732"), "{}", check.detail);
        assert!(
            check.detail.contains(&bundle.display().to_string()),
            "{}",
            check.detail
        );
        assert!(check.detail.contains("thread/start"), "{}", check.detail);
        assert!(
            check.detail.contains("adopted") && check.detail.contains("thread/resume"),
            "diagnostics state the start-only ownership rule: {}",
            check.detail
        );
        assert!(
            !check.detail.contains("尚未接入")
                && !check.detail.contains("actual injection is not yet active"),
            "doctor reflects that injection is active: {}",
            check.detail
        );
        assert!(
            !check.detail.contains("将使用") && !check.detail.contains("will use"),
            "doctor must not claim threads already receive the plan: {}",
            check.detail
        );
        assert!(check.detail.contains("notify"), "{}", check.detail);
        assert!(check.detail.contains("turn-ended"), "{}", check.detail);
        assert!(
            !check.detail.contains("SKY_CUA_NATIVE_PIPE"),
            "doctor must not echo private pipe env: {}",
            check.detail
        );
    }

    #[test]
    fn doctor_reports_helper_host_mode_when_the_desktop_helper_exists() {
        use crate::codex::computer_use::{CHECK_LABEL, ComputerUsePlatform};

        let root = tempfile::tempdir().unwrap();
        let active = active_client(
            "[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\ncomputer_use = true\n",
        );
        let (environment, runtime, _bundle) = computer_use_environment(root.path(), true);
        let helper = crate::codex::computer_use_host::helper_path(&runtime);
        std::fs::create_dir_all(helper.parent().unwrap()).unwrap();
        std::fs::write(&helper, "fixture").unwrap();
        let package = runtime.join("bin/node_modules/@oai/sky/package.json");
        std::fs::create_dir_all(package.parent().unwrap()).unwrap();
        std::fs::write(
            &package,
            format!(
                r#"{{"version":"{}"}}"#,
                crate::codex::computer_use_host::SUPPORTED_HELPER_VERSION
            ),
        )
        .unwrap();

        let checks = codex_diagnostic_checks(Some(&active), Some(&environment), ComputerUsePlatform::Windows);
        let check = checks
            .iter()
            .find(|check| check.label == CHECK_LABEL)
            .expect("the Computer Use row");
        assert_eq!(check.status, CheckStatus::Pass, "{check:?}");
        assert!(check.detail.contains("helper-host"), "{}", check.detail);
        assert!(
            check.detail.contains("node_repl 沙箱保持启用"),
            "{}",
            check.detail
        );
        assert!(
            check.detail.contains(r"\\.\pipe\cola-cua-helper-"),
            "{}",
            check.detail
        );
        assert!(
            check.detail.contains(&helper.display().to_string()),
            "{}",
            check.detail
        );
        assert!(
            !check.detail.contains("legacy-disable-sandbox"),
            "{}",
            check.detail
        );
    }

    #[test]
    fn doctor_reports_legacy_disable_sandbox_when_the_helper_is_missing() {
        use crate::codex::computer_use::{CHECK_LABEL, ComputerUsePlatform};

        let root = tempfile::tempdir().unwrap();
        let active = active_client(
            "[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\ncomputer_use = true\n",
        );
        let (environment, runtime, _bundle) = computer_use_environment(root.path(), true);
        let expected_helper = crate::codex::computer_use_host::helper_path(&runtime);

        let checks = codex_diagnostic_checks(Some(&active), Some(&environment), ComputerUsePlatform::Windows);
        let check = checks
            .iter()
            .find(|check| check.label == CHECK_LABEL)
            .expect("the Computer Use row");
        assert_eq!(check.status, CheckStatus::Pass, "{check:?}");
        assert!(
            check.detail.contains("legacy-disable-sandbox"),
            "{}",
            check.detail
        );
        assert!(check.detail.contains("--disable-sandbox"), "{}", check.detail);
        assert!(
            check.detail.contains(&expected_helper.display().to_string()),
            "{}",
            check.detail
        );
    }

    #[test]
    fn doctor_has_no_computer_use_row_for_opencode_clients() {
        use crate::codex::computer_use::{CHECK_LABEL, ComputerUsePlatform};

        let root = tempfile::tempdir().unwrap();
        let active = active_client(
            "[bridge]\ndefault_client = \"default\"\n\n[clients.ada]\nkind = \"codex\"\ncomputer_use = true\n",
        );
        let (environment, _runtime, _bundle) = computer_use_environment(root.path(), true);
        assert_eq!(active.kind, config::ClientKind::Opencode);
        let checks = codex_diagnostic_checks(Some(&active), Some(&environment), ComputerUsePlatform::Windows);
        assert!(
            checks.iter().all(|check| check.label != CHECK_LABEL),
            "OpenCode must not claim Codex Computer Use support: {checks:?}"
        );
    }

    #[test]
    fn doctor_reports_disabled_computer_use_as_unsupported_on_non_windows() {
        use crate::codex::computer_use::{CHECK_LABEL, ComputerUsePlatform};

        let root = tempfile::tempdir().unwrap();
        let active = active_client("[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\n");
        let (environment, _runtime, _bundle) = computer_use_environment(root.path(), true);
        let checks = codex_diagnostic_checks(
            Some(&active),
            Some(&environment),
            ComputerUsePlatform::Unsupported,
        );
        let check = checks
            .iter()
            .find(|check| check.label == CHECK_LABEL)
            .expect("the Computer Use row");
        assert_eq!(check.status, CheckStatus::Pass, "{check:?}");
        assert!(check.detail.contains("不受支持"), "{}", check.detail);
        assert!(check.detail.contains("Windows"), "{}", check.detail);
        assert!(check.detail.contains("未启用"), "{}", check.detail);
    }

    struct EnvVarGuard {
        previous: Option<std::ffi::OsString>,
    }

    impl EnvVarGuard {
        fn set_relative_codex_home(value: &str) -> Self {
            let previous = std::env::var_os("CODEX_HOME");
            unsafe { std::env::set_var("CODEX_HOME", value) };
            Self { previous }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.previous {
                    Some(value) => std::env::set_var("CODEX_HOME", value),
                    None => std::env::remove_var("CODEX_HOME"),
                }
            }
        }
    }

    /// #1468: an active Codex client with an unresolvable environment (such as
    /// a relative `CODEX_HOME`) still gets the Computer Use row with a named
    /// cause instead of silently losing the diagnostic.
    #[test]
    fn doctor_reports_codex_environment_error_in_computer_use_row() {
        use crate::codex::computer_use::{CHECK_LABEL, ComputerUsePlatform};

        let error = {
            let _guard = EnvVarGuard::set_relative_codex_home(".relative-codex-home");
            crate::codex::discovery::Environment::from_env()
                .expect_err("relative CODEX_HOME must fail environment resolution")
        };
        assert!(error.to_string().contains("CODEX_HOME"), "{error}");

        let enabled = active_client(
            "[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\ncomputer_use = true\n",
        );
        let checks = codex_environment_error_checks(Some(&enabled), &error, ComputerUsePlatform::Windows);
        let check = checks
            .iter()
            .find(|check| check.label == CHECK_LABEL)
            .expect("the Computer Use row");
        assert_eq!(check.status, CheckStatus::Fail, "{check:?}");
        assert!(check.detail.contains("已启用"), "{}", check.detail);
        assert!(check.detail.contains("computer_use = true"), "{}", check.detail);
        assert!(check.detail.contains("CODEX_HOME"), "{}", check.detail);
        assert!(check.detail.contains("absolute"), "{}", check.detail);
        assert!(
            check.detail.contains("修复") && check.detail.contains("cola doctor"),
            "{}",
            check.detail
        );

        let disabled =
            active_client("[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\n");
        let checks = codex_environment_error_checks(Some(&disabled), &error, ComputerUsePlatform::Windows);
        let check = checks
            .iter()
            .find(|check| check.label == CHECK_LABEL)
            .expect("the Computer Use row");
        assert_eq!(check.status, CheckStatus::Pass, "{check:?}");
        assert!(check.detail.contains("未启用"), "{}", check.detail);
        assert!(check.detail.contains("computer_use = false"), "{}", check.detail);
        assert!(check.detail.contains("CODEX_HOME"), "{}", check.detail);
        assert!(
            doctor_ok(&checks),
            "disabled with an unresolved environment is informational: {checks:?}"
        );

        let opencode = active_client(
            "[bridge]\ndefault_client = \"default\"\n\n[clients.ada]\nkind = \"codex\"\ncomputer_use = true\n",
        );
        assert_eq!(opencode.kind, config::ClientKind::Opencode);
        let checks = codex_environment_error_checks(Some(&opencode), &error, ComputerUsePlatform::Windows);
        assert!(
            checks.iter().all(|check| check.label != CHECK_LABEL),
            "OpenCode must not get a Codex Computer Use row: {checks:?}"
        );
    }
}
