//! Codex installation topology: which runtimes exist on the machine and which
//! one cola selects (#1459).

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use serde::Serialize;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InstallationProfile {
    DesktopOnly,
    CliOnly,
    Both,
    None,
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
        }
    }

    pub(crate) fn uses_desktop(self) -> bool {
        matches!(self, Self::DesktopOnly | Self::Both)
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
    pub(crate) profile: String,
    pub(crate) cli_installed: bool,
    pub(crate) selected_cli: Option<SelectedCliReport>,
}

pub(crate) fn cli_installed(environment: &Environment) -> bool {
    which_client(&environment.cli).is_some()
}

pub(crate) fn profile_for(environment: &Environment) -> InstallationProfile {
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

#[cfg(windows)]
pub(crate) fn desktop_executable() -> anyhow::Result<PathBuf> {
    let query = query_windows_desktop();
    if let Some(error) = query.error {
        anyhow::bail!("{error}");
    }
    let Some(location) = query.install_location else {
        anyhow::bail!("ChatGPT Desktop (OpenAI.Codex) is not installed");
    };
    let exe = location.join("app").join("ChatGPT.exe");
    anyhow::ensure!(
        exe.is_file(),
        "ChatGPT Desktop executable is missing: {}",
        exe.display()
    );
    Ok(exe)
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
    is_file: impl FnOnce(&Path) -> bool,
    probe: impl FnOnce(&Path) -> Option<String>,
) -> DesktopInstallation {
    let mut installation = DesktopInstallation {
        installed: true,
        package_version,
        install_location: Some(install_location),
        bundled_path: Some(bundled.clone()),
        ..DesktopInstallation::default()
    };
    if !is_file(&bundled) {
        installation.runtime_error = Some(format!(
            "Desktop bundled Codex runtime is missing at `{}`",
            bundled.display()
        ));
        return installation;
    }
    match probe(&bundled) {
        Some(version) => {
            installation.bundled_binary = Some(bundled);
            installation.bundled_version = Some(version);
        }
        None => {
            installation.runtime_error = Some(format!(
                "Desktop bundled Codex runtime at `{}` could not run `--version` \
                 (the packaged binary may be encrypted, access-denied, or incompatible)",
                bundled.display()
            ));
        }
    }
    installation
}

#[cfg(target_os = "macos")]
fn probe_macos_desktop() -> DesktopInstallation {
    let mut candidates = vec![PathBuf::from("/Applications/ChatGPT.app")];
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join("Applications/ChatGPT.app"));
    }
    let Some(location) = candidates.into_iter().find(|path| path.is_dir()) else {
        return DesktopInstallation::default();
    };
    let bundled = location.join("Contents").join("Resources").join("codex");
    assess_installed_desktop(
        None,
        location,
        bundled,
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
        .find(|token| token.starts_with(|c: char| c.is_ascii_digit()) && token.contains('.'))
        .map(str::to_string)
}
