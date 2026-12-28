//! Codex installation topology: which runtimes exist on the machine and which
//! one cola selects (#1459).

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use serde::Serialize;

use crate::status::Check;

use super::discovery::{Environment, which_client};

const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(windows)]
const QUERY_TIMEOUT: Duration = Duration::from_secs(10);

/// What was observed about the Desktop application and its bundled runtime.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DesktopInstallation {
    pub(crate) installed: bool,
    pub(crate) package_version: Option<String>,
    pub(crate) install_location: Option<PathBuf>,
    /// The expected or discovered bundled runtime path, even when unusable.
    pub(crate) bundled_path: Option<PathBuf>,
    /// The bundled runtime only when it exists and answers `--version`.
    pub(crate) bundled_binary: Option<PathBuf>,
    pub(crate) bundled_version: Option<String>,
    pub(crate) runtime_error: Option<String>,
    pub(crate) query_error: Option<String>,
}

impl DesktopInstallation {
    pub(crate) fn bundled_usable(&self) -> Option<&Path> {
        self.bundled_binary.as_deref()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) enum InstallationProfile {
    #[serde(rename = "desktop-only")]
    DesktopOnly,
    #[serde(rename = "cli-only")]
    CliOnly,
    #[serde(rename = "both")]
    Both,
    #[serde(rename = "none")]
    None,
    #[serde(rename = "unknown")]
    Unknown,
}

impl InstallationProfile {
    pub(crate) fn from_installed(desktop: bool, cli: bool) -> Self {
        match (desktop, cli) {
            (true, false) => Self::DesktopOnly,
            (false, true) => Self::CliOnly,
            (true, true) => Self::Both,
            (false, false) => Self::None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::DesktopOnly => "desktop-only",
            Self::CliOnly => "cli-only",
            Self::Both => "both",
            Self::None => "none",
            Self::Unknown => "unknown",
        }
    }

    pub(crate) fn uses_desktop(self) -> bool {
        matches!(self, Self::DesktopOnly | Self::Both | Self::Unknown)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CliSource {
    DaemonManaged,
    CompanionManaged,
    Cli,
    DesktopBundle,
}

impl CliSource {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::DaemonManaged => "daemon-managed",
            Self::CompanionManaged => "companion-managed",
            Self::Cli => "cli",
            Self::DesktopBundle => "desktop-bundle",
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct SelectedCliReport {
    pub(crate) source: String,
    pub(crate) path: String,
    pub(crate) version: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct InstallationInfo {
    pub(crate) profile: InstallationProfile,
    pub(crate) cli_installed: bool,
    pub(crate) selected_cli: Option<SelectedCliReport>,
}

pub(crate) struct InstallationCheckFacts<'a> {
    pub(crate) profile: InstallationProfile,
    pub(crate) desktop_supported: bool,
    pub(crate) runtime_error: Option<&'a str>,
    pub(crate) query_error: Option<&'a str>,
    pub(crate) bundle_path: Option<&'a str>,
    pub(crate) bundle_version: Option<&'a str>,
    pub(crate) selected: Option<&'a SelectedCliReport>,
}

pub(crate) fn selected_cli_label(selected: Option<&SelectedCliReport>) -> String {
    match selected {
        Some(selected) => format!(
            "✅ {} — {}{}",
            selected.source,
            selected.path,
            selected
                .version
                .as_ref()
                .map(|version| format!("（{version}）"))
                .unwrap_or_else(|| "（版本未知）".to_string())
        ),
        None => "❌ 未找到可执行的 Codex CLI 或 Desktop 内置 runtime".to_string(),
    }
}

/// Whether the host has a supported ChatGPT Desktop topology (Windows/macOS).
pub(crate) const fn desktop_platform_supported() -> bool {
    cfg!(any(windows, target_os = "macos"))
}

pub(crate) fn installation_check(facts: &InstallationCheckFacts<'_>) -> Check {
    match facts.profile {
        InstallationProfile::None => installation_check_none(facts),
        InstallationProfile::DesktopOnly => installation_check_desktop_only(facts),
        InstallationProfile::Both => installation_check_both(facts),
        InstallationProfile::CliOnly => installation_check_cli_only(facts),
        InstallationProfile::Unknown => installation_check_unknown(facts),
    }
}

fn installation_check_none(facts: &InstallationCheckFacts<'_>) -> Check {
    let extra = facts
        .query_error
        .map(|error| format!("（且无法确认 ChatGPT Desktop 安装状态：{error}）"))
        .unwrap_or_default();
    if facts.desktop_supported {
        return Check::fail(
            "Codex 安装画像",
            format!(
                "未检测到 Codex CLI 或 ChatGPT Desktop{extra}——安装 Codex CLI 并加入 PATH，或安装 ChatGPT Desktop"
            ),
        );
    }
    Check::fail(
        "Codex 安装画像",
        format!("未检测到 Codex CLI{extra}——当前平台不支持 ChatGPT Desktop；安装 Codex CLI 并加入 PATH"),
    )
}

fn installation_check_desktop_only(facts: &InstallationCheckFacts<'_>) -> Check {
    if facts.selected.is_none() {
        return match facts.runtime_error {
            Some(error) => Check::fail(
                "Codex 安装画像",
                format!(
                    "Desktop-only：ChatGPT Desktop 已安装，但内置 Codex runtime 不可用：{error}；安装独立 Codex CLI 到 PATH，或修复/重装 ChatGPT Desktop"
                ),
            ),
            None => Check::fail(
                "Codex 安装画像",
                "Desktop-only：未找到可执行的 ChatGPT Desktop 内置 Codex runtime",
            ),
        };
    }
    if let Some(error) = facts.runtime_error {
        return Check::warn(
            "Codex 安装画像",
            format!(
                "Desktop-only：{} 可用，但 ChatGPT Desktop 内置 Codex runtime 不可用：{error}；当前使用已选中的 runtime",
                selected_cli_label(facts.selected)
            ),
        );
    }
    Check::pass(
        "Codex 安装画像",
        format!(
            "Desktop-only：{}；ChatGPT Desktop 内置 Codex runtime {}（{}）",
            selected_cli_label(facts.selected),
            facts.bundle_path.unwrap_or("<unknown>"),
            facts.bundle_version.unwrap_or("版本未知")
        ),
    )
}

fn installation_check_both(facts: &InstallationCheckFacts<'_>) -> Check {
    if facts.selected.is_none() {
        return Check::fail(
            "Codex 安装画像",
            "Both：未找到可执行的 Codex CLI 或 Desktop 内置 runtime",
        );
    }
    let selected = selected_cli_label(facts.selected);
    match (facts.runtime_error, facts.query_error) {
        (Some(error), _) => Check::warn(
            "Codex 安装画像",
            format!(
                "Both：{selected}；ChatGPT Desktop 已安装但内置 Codex runtime 不可用：{error}；不会静默切换到内置 runtime"
            ),
        ),
        (_, Some(error)) => Check::warn(
            "Codex 安装画像",
            format!("Both：{selected}；无法复核 ChatGPT Desktop 内置 runtime：{error}"),
        ),
        _ => Check::pass(
            "Codex 安装画像",
            format!(
                "Both：{selected}；ChatGPT Desktop 内置 runtime {}（{}）",
                facts.bundle_path.unwrap_or("<unknown>"),
                facts.bundle_version.unwrap_or("版本未知")
            ),
        ),
    }
}

fn installation_check_cli_only(facts: &InstallationCheckFacts<'_>) -> Check {
    if facts.selected.is_none() {
        return Check::fail(
            "Codex 安装画像",
            "CLI-only：未找到可执行的 Codex CLI——把 `codex` 放到 PATH 或修复安装后重试",
        );
    }
    if let Some(error) = facts.query_error {
        return Check::warn(
            "Codex 安装画像",
            format!(
                "CLI-only：{}；无法确认 ChatGPT Desktop 是否安装：{error}",
                selected_cli_label(facts.selected)
            ),
        );
    }
    if !facts.desktop_supported {
        return Check::pass(
            "Codex 安装画像",
            format!(
                "CLI-only：{}；当前平台不支持 ChatGPT Desktop（直接通过 AF_UNIX 控制套接字连接共享 daemon）",
                selected_cli_label(facts.selected)
            ),
        );
    }
    Check::pass(
        "Codex 安装画像",
        format!(
            "CLI-only：{}；未安装 ChatGPT Desktop（不需要 Desktop/bridge/Desktop 环境变量）",
            selected_cli_label(facts.selected)
        ),
    )
}

fn installation_check_unknown(facts: &InstallationCheckFacts<'_>) -> Check {
    let error = facts
        .query_error
        .unwrap_or("Desktop install query failed without a reason");
    if facts.selected.is_none() {
        return Check::fail(
            "Codex 安装画像",
            format!(
                "无法确认 ChatGPT Desktop 安装状态：{error}；未找到可执行的 Codex CLI——检查 Appx 包状态，或安装 Codex CLI 到 PATH 后重试"
            ),
        );
    }
    Check::warn(
        "Codex 安装画像",
        format!(
            "{}；无法确认 ChatGPT Desktop 安装状态：{error}；检查 Appx 包状态或重试",
            selected_cli_label(facts.selected)
        ),
    )
}

pub(crate) fn path_cli_installed() -> bool {
    which_client(Path::new("codex")).is_some()
}

pub(crate) fn cli_installed(environment: &Environment) -> bool {
    which_client(&environment.cli).is_some()
}

pub(crate) fn profile_for(environment: &Environment) -> InstallationProfile {
    if environment.desktop.query_error.is_some() {
        return InstallationProfile::Unknown;
    }
    InstallationProfile::from_installed(environment.desktop.installed, cli_installed(environment))
}

/// Detect the Desktop installation once per process. The query is a bounded
/// PowerShell/Appx lookup on Windows, so repeated discovery passes reuse it.
pub(crate) fn detect_desktop() -> DesktopInstallation {
    static CACHE: OnceLock<DesktopInstallation> = OnceLock::new();
    CACHE.get_or_init(probe_desktop).clone()
}

fn probe_desktop() -> DesktopInstallation {
    #[cfg(windows)]
    {
        return windows_installation_from_query(query_windows_desktop());
    }
    #[cfg(target_os = "macos")]
    {
        return probe_macos_desktop();
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        DesktopInstallation::default()
    }
}

#[cfg(any(windows, test))]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DesktopPackageQuery {
    pub(crate) package_version: Option<String>,
    pub(crate) install_location: Option<PathBuf>,
    pub(crate) error: Option<String>,
}

#[cfg(any(windows, test))]
pub(crate) fn parse_appx_query(stdout: &str) -> DesktopPackageQuery {
    let mut query = DesktopPackageQuery::default();
    for line in stdout.lines() {
        let line = line.trim();
        if let Some(version) = line.strip_prefix("VERSION=")
            && !version.trim().is_empty()
        {
            query.package_version = Some(version.trim().to_string());
        }
        if let Some(location) = line.strip_prefix("LOCATION=")
            && !location.trim().is_empty()
        {
            query.install_location = Some(PathBuf::from(location.trim()));
        }
    }
    query
}

#[cfg(windows)]
pub(crate) fn query_windows_desktop() -> DesktopPackageQuery {
    const SCRIPT: &str = "$ErrorActionPreference='Stop'; \
        $p = Get-AppxPackage -Name OpenAI.Codex | Select-Object -First 1; \
        if ($null -ne $p) { Write-Output ('VERSION=' + $p.Version); \
        Write-Output ('LOCATION=' + $p.InstallLocation) }";
    let Some(output) = crate::process::output_with_deadline(
        "powershell.exe",
        &["-NoProfile", "-NonInteractive", "-Command", SCRIPT],
        QUERY_TIMEOUT,
    ) else {
        return DesktopPackageQuery {
            error: Some("querying ChatGPT Desktop install path timed out or could not run".to_string()),
            ..DesktopPackageQuery::default()
        };
    };
    if !output.status.success() {
        return DesktopPackageQuery {
            error: Some("`Get-AppxPackage -Name OpenAI.Codex` failed".to_string()),
            ..DesktopPackageQuery::default()
        };
    }
    parse_appx_query(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(any(windows, test))]
pub(crate) fn desktop_executable_from(
    query: DesktopPackageQuery,
    is_file: impl FnOnce(&Path) -> bool,
) -> anyhow::Result<PathBuf> {
    if let Some(error) = query.error {
        anyhow::bail!("{error}");
    }
    let Some(location) = query.install_location else {
        anyhow::bail!("ChatGPT Desktop (OpenAI.Codex) is not installed");
    };
    let exe = location.join("app").join("ChatGPT.exe");
    anyhow::ensure!(
        is_file(&exe),
        "ChatGPT Desktop executable is missing: {}",
        exe.display()
    );
    Ok(exe)
}

#[cfg(windows)]
pub(crate) fn desktop_executable() -> anyhow::Result<PathBuf> {
    desktop_executable_from(query_windows_desktop(), |path| path.is_file())
}

#[cfg(windows)]
fn windows_installation_from_query(query: DesktopPackageQuery) -> DesktopInstallation {
    if let Some(error) = query.error {
        return DesktopInstallation {
            query_error: Some(error),
            ..DesktopInstallation::default()
        };
    }
    let Some(location) = query.install_location else {
        return DesktopInstallation::default();
    };
    let bundled = location.join("app").join("resources").join("codex.exe");
    assess_installed_desktop(
        query.package_version,
        location,
        bundled,
        crate::update::is_executable_file,
        cli_version,
    )
}

#[cfg(any(windows, target_os = "macos", test))]
pub(crate) fn assess_installed_desktop(
    package_version: Option<String>,
    install_location: PathBuf,
    bundled: PathBuf,
    is_file: impl Fn(&Path) -> bool,
    probe: impl Fn(&Path) -> Option<String>,
) -> DesktopInstallation {
    assess_installed_desktop_candidates(package_version, install_location, vec![bundled], is_file, probe)
}

#[cfg(any(windows, target_os = "macos", test))]
fn assess_installed_desktop_candidates(
    package_version: Option<String>,
    install_location: PathBuf,
    candidates: Vec<PathBuf>,
    is_file: impl Fn(&Path) -> bool,
    probe: impl Fn(&Path) -> Option<String>,
) -> DesktopInstallation {
    let mut installation = DesktopInstallation {
        installed: true,
        package_version,
        install_location: Some(install_location),
        bundled_path: candidates.first().cloned(),
        ..DesktopInstallation::default()
    };
    let mut missing = Vec::new();
    let mut unusable = Vec::new();
    for candidate in &candidates {
        if !is_file(candidate) {
            missing.push(candidate.clone());
            continue;
        }
        if let Some(version) = probe(candidate) {
            installation.bundled_path = Some(candidate.clone());
            installation.bundled_binary = Some(candidate.clone());
            installation.bundled_version = Some(version);
            return installation;
        }
        unusable.push(candidate.clone());
    }
    let listed = |paths: &[PathBuf]| {
        paths
            .iter()
            .map(|path| format!("`{}`", path.display()))
            .collect::<Vec<_>>()
            .join(", ")
    };
    if unusable.is_empty() {
        installation.runtime_error = Some(format!(
            "Desktop bundled Codex runtime is missing at {}",
            listed(&missing)
        ));
    } else if missing.is_empty() {
        installation.bundled_path = unusable.first().cloned();
        installation.runtime_error = Some(format!(
            "Desktop bundled Codex runtime at {} could not run `--version` \
             (the packaged binary may be encrypted, access-denied, or incompatible)",
            listed(&unusable)
        ));
    } else {
        installation.bundled_path = unusable.first().cloned();
        installation.runtime_error = Some(format!(
            "Desktop bundled Codex runtime is unavailable: {} could not run `--version` \
             (the packaged binary may be encrypted, access-denied, or incompatible); \
             missing at {}",
            listed(&unusable),
            listed(&missing)
        ));
    }
    installation
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn macos_bundled_candidates(location: &Path) -> Vec<PathBuf> {
    let resources = location.join("Contents").join("Resources");
    vec![
        resources
            .join("codex-cli")
            .join("CodexCLI.app")
            .join("Contents")
            .join("MacOS")
            .join("codex"),
        resources.join("codex-cli").join("bin").join("codex"),
        resources.join("codex"),
    ]
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn assess_macos_installed_desktop(
    location: PathBuf,
    is_file: impl Fn(&Path) -> bool,
    probe: impl Fn(&Path) -> Option<String>,
) -> DesktopInstallation {
    let candidates = macos_bundled_candidates(&location);
    assess_installed_desktop_candidates(None, location, candidates, is_file, probe)
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn probe_macos_desktop_at(
    locations: Vec<PathBuf>,
    is_dir: impl Fn(&Path) -> bool,
    is_file: impl Fn(&Path) -> bool,
    probe: impl Fn(&Path) -> Option<String>,
) -> DesktopInstallation {
    let Some(location) = locations.into_iter().find(|path| is_dir(path)) else {
        return DesktopInstallation::default();
    };
    assess_macos_installed_desktop(location, is_file, probe)
}

#[cfg(target_os = "macos")]
fn probe_macos_desktop() -> DesktopInstallation {
    let mut locations = vec![PathBuf::from("/Applications/ChatGPT.app")];
    if let Some(home) = dirs::home_dir() {
        locations.push(home.join("Applications/ChatGPT.app"));
    }
    probe_macos_desktop_at(
        locations,
        |path| path.is_dir(),
        crate::update::is_executable_file,
        cli_version,
    )
}

/// The CLI version reported by `path --version`, normalised to its version token.
pub(crate) fn cli_version(path: &Path) -> Option<String> {
    let program = path.to_str()?;
    let output = crate::process::output_with_deadline(program, &["--version"], VERSION_TIMEOUT)?;
    output
        .status
        .success()
        .then(|| parse_version_output(&output.stdout))
        .flatten()
}

pub(crate) fn parse_version_output(stdout: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stdout);
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    line.split_whitespace()
        .find(|token| semver::Version::parse(token).is_ok())
        .map(str::to_string)
}
