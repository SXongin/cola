//! `cola companion`: the user-scoped supervisor for the shared Codex setup on
//! Windows and macOS (#1048, ADR-0136, ADR-0141), and the headless shared
//! daemon supervisor on Linux (ADR-0140). It supervises the official `codex
//! app-server daemon`, the Windows loopback TCP↔AF_UNIX bridge when needed, and
//! cola; owns the Desktop transport mode (shared vs standalone); and reports the
//! topology without copying Desktop's per-thread config/env (#1295).

mod bridge;
mod platform;
mod state;
mod supervise;
mod topology;

use std::io::IsTerminal;
use std::time::Duration;

use tracing_subscriber::EnvFilter;
use tracing_subscriber::util::SubscriberInitExt;

use crate::autostart::AutostartAction;
use crate::state::StateLayout;

pub(crate) use bridge::DEFAULT_PORT;
pub(crate) use supervise::stop_runtime;

/// The live supervisor PID, if one holds the companion lock.
pub(crate) fn running_supervisor_pid() -> Option<i32> {
    state::supervisor_pid(&StateLayout::default())
}

#[derive(Debug, clap::Subcommand)]
pub(crate) enum CompanionAction {
    /// Print the companion mode and the daemon/bridge/cola/Desktop topology.
    Status {
        /// Emit the same facts as JSON for scripts.
        #[arg(long)]
        json: bool,
    },
    /// Check the companion topology and exit non-zero when a check fails.
    Doctor {
        /// Emit the checks as JSON on stdout.
        #[arg(long)]
        json: bool,
    },
    /// Tail the companion supervisor log (`~/.cola/companion.log`).
    Logs {
        /// Stream new lines as they are appended (blocks; Ctrl-C to stop).
        #[arg(short, long)]
        follow: bool,
        /// How many lines to print.
        #[arg(short = 'n', long, default_value_t = 50)]
        lines: usize,
        /// Read a rotated day's file (`companion-YYYY-MM-DD.log`).
        #[arg(long, value_name = "YYYY-MM-DD")]
        date: Option<String>,
    },
    /// Show or switch the Desktop transport mode (`shared` / `standalone`).
    Mode {
        /// Omit to show the current mode.
        #[arg(value_enum)]
        mode: Option<CliMode>,
    },
    /// Run the foreground supervisor loop (normally launched by autostart).
    Run {
        /// Seconds between supervision passes (minimum 1).
        #[arg(long, default_value_t = 15)]
        interval: u64,
    },
    /// Run one supervision pass now and print the resulting status.
    Repair,
    /// Run the loopback TCP↔AF_UNIX bridge (started by the supervisor).
    Bridge {
        /// Loopback TCP port for Desktop's `ws://127.0.0.1:<port>` override.
        #[arg(long, default_value_t = DEFAULT_PORT)]
        port: u16,
    },
    /// Launch ChatGPT Desktop with the current transport mode.
    Desktop {
        /// Launch standalone (embedded server) even if the saved mode is shared.
        #[arg(long)]
        standalone: bool,
    },
    /// Stop the companion/cola and remove autostart plus the shared env.
    Uninstall {
        /// Skip the confirmation prompt.
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum CliMode {
    Shared,
    Standalone,
}

impl From<CliMode> for state::Mode {
    fn from(value: CliMode) -> Self {
        match value {
            CliMode::Shared => state::Mode::Shared,
            CliMode::Standalone => state::Mode::Standalone,
        }
    }
}

pub(crate) async fn run(action: CompanionAction, explicit_config: Option<&str>) -> anyhow::Result<()> {
    match action {
        CompanionAction::Status { json } => {
            let status = topology::gather(explicit_config, DEFAULT_PORT).await;
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                print!("{}", topology::render_status(&status));
            }
        }
        CompanionAction::Doctor { json } => {
            let status = topology::gather(explicit_config, DEFAULT_PORT).await;
            let checks = topology::doctor_checks(&status);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&topology::doctor_json(&checks))?
                );
            } else {
                print!("{}", topology::render_doctor(&checks));
            }
            if !topology::doctor_ok(&checks) {
                std::process::exit(1);
            }
        }
        CompanionAction::Logs { follow, lines, date } => {
            let path = StateLayout::default().companion_log();
            crate::logging::run_logs(&path, follow, lines, date.as_deref())?;
        }
        CompanionAction::Mode { mode } => match mode {
            Some(mode) => set_mode(state::Mode::from(mode)).await?,
            None => show_mode()?,
        },
        CompanionAction::Run { interval } => {
            setup_logging(explicit_config, StateLayout::default().companion_log())?;
            supervise::run(explicit_config, Duration::from_secs(interval)).await?;
        }
        CompanionAction::Repair => {
            setup_logging(explicit_config, StateLayout::default().companion_log())?;
            supervise::repair(explicit_config).await?;
            let status = topology::gather(explicit_config, DEFAULT_PORT).await;
            print!("{}", topology::render_status(&status));
        }
        CompanionAction::Bridge { port } => {
            setup_logging(explicit_config, StateLayout::default().companion_bridge_log())?;
            let environment = crate::codex::discovery::Environment::from_env()?;
            let layout = StateLayout::default();
            bridge::run(environment.socket(), port, Some(layout.companion_bridge_pid()))?;
        }
        CompanionAction::Desktop { standalone } => launch_desktop(standalone).await?,
        CompanionAction::Uninstall { yes } => uninstall(yes)?,
    }
    Ok(())
}

fn setup_logging(explicit_config: Option<&str>, log_path: std::path::PathBuf) -> anyhow::Result<()> {
    let days = crate::config::resolve_path_from_env(explicit_config)
        .and_then(|path| crate::config::load(&path).ok())
        .map(|cfg| cfg.bridge.log_days)
        .unwrap_or(14);
    let daily = crate::logging::DailyLog::new(log_path, days)?;
    let mirror = std::io::stdout()
        .is_terminal()
        .then_some(std::io::stdout as fn() -> std::io::Stdout);
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| "cola=info".into());
    let _ = crate::logging::subscriber(daily, mirror, filter).try_init();
    Ok(())
}

fn show_mode() -> anyhow::Result<()> {
    let host = platform::host_platform();
    if !host.supports_desktop() {
        println!(
            "Companion 拓扑: {} 共享 Codex app-server daemon（AF_UNIX 控制套接字直连，无 Desktop bridge）",
            host.label()
        );
        println!(
            "Desktop 传输模式: 不适用（{} 不支持 ChatGPT Desktop）",
            host.label()
        );
        return Ok(());
    }
    let layout = StateLayout::default();
    let mode = state::load_mode(&layout)?;
    let detected = crate::codex::installation::detect_desktop();
    let profile = match crate::codex::discovery::Environment::from_env() {
        Ok(environment) => crate::codex::installation::profile_for(&environment),
        Err(_) if detected.query_error.is_some() => crate::codex::installation::InstallationProfile::Unknown,
        Err(_) => crate::codex::installation::InstallationProfile::from_installed(
            detected.installed,
            crate::codex::installation::path_cli_installed(),
        ),
    };
    println!("Companion 模式: {}", mode.as_str());
    if !profile.uses_desktop() {
        println!("环境变量: {} 画像不管理 Desktop 传输环境变量", profile.as_str());
        return Ok(());
    }
    let action = platform::env_action(mode, DEFAULT_PORT);
    let observation = platform::read_managed_env(&action);
    let env = topology::env_status(mode, &action, observation);
    println!("环境变量: {}", env.detail);
    Ok(())
}

async fn set_mode(mode: state::Mode) -> anyhow::Result<()> {
    let host = platform::host_platform();
    if !host.supports_desktop() {
        anyhow::bail!(
            "`cola companion mode` 仅设置 ChatGPT Desktop 的传输模式；{} 不支持 ChatGPT \
             Desktop。Linux 等平台直接通过 AF_UNIX 控制套接字共享 Codex app-server daemon，请使用 \
             `cola companion status` / `repair`",
            host.label()
        );
    }
    set_mode_at(mode, &StateLayout::default(), DEFAULT_PORT, None, host).await?;
    if platform::relaunch_running_desktop_for_mode(mode)? {
        println!("已重启 ChatGPT Desktop 以应用 {} 模式。", mode.as_str());
    }
    Ok(())
}

async fn set_mode_at(
    mode: state::Mode,
    layout: &StateLayout,
    port: u16,
    environment: Option<&crate::codex::discovery::Environment>,
    host: platform::HostPlatform,
) -> anyhow::Result<()> {
    let _ = state::load_mode(layout)?;
    let owned;
    let environment = match environment {
        Some(environment) => Some(environment),
        None => {
            owned = crate::codex::discovery::Environment::from_env().ok();
            owned.as_ref()
        }
    };
    let detected = crate::codex::installation::detect_desktop();
    let profile = match environment {
        Some(environment) => crate::codex::installation::profile_for(environment),
        None if detected.query_error.is_some() => crate::codex::installation::InstallationProfile::Unknown,
        None => crate::codex::installation::InstallationProfile::from_installed(
            detected.installed,
            crate::codex::installation::path_cli_installed(),
        ),
    };
    let desktop_uncertain = environment
        .map(|environment| environment.desktop.query_error.is_some())
        .unwrap_or_else(|| detected.query_error.is_some());
    let uses_desktop = profile.uses_desktop() || desktop_uncertain;
    if mode == state::Mode::Shared && uses_desktop {
        ensure_shared_services(host, port, layout, environment).await?;
    }
    println!("Companion 模式: {}", mode.as_str());
    if uses_desktop {
        let action = platform::env_action_for(host, mode, port);
        platform::apply_env(&action)?;
        let observation = platform::read_managed_env(&action);
        let env = topology::env_status(mode, &action, observation);
        state::save_mode(layout, mode)?;
        println!("环境变量: {}", env.detail);
        if matches!(action, platform::EnvAction::Unsupported) {
            println!("提示: 当前平台不管理 Desktop 环境变量；模式仅保存在 ~/.cola/companion.json。");
        }
        if mode == state::Mode::Standalone && host.uses_bridge() {
            match platform::bridge_listener(port, &layout.companion_bridge_pid()) {
                platform::BridgeListener::Owned(_) => {}
                platform::BridgeListener::Absent => println!(
                    "提示: bridge 尚未监听 127.0.0.1:{port}；运行 `cola companion repair` 或 `cola autostart enable`。"
                ),
                platform::BridgeListener::Foreign(detail) => println!(
                    "提示: 端口 {port} 已被其他进程占用（{detail}）；停止该进程后运行 `cola companion repair`。"
                ),
            }
        }
        if host == platform::HostPlatform::Macos {
            println!("提示: 若 ChatGPT Desktop 正在运行，将自动退出并重新打开以应用新的传输模式。");
        } else {
            println!("提示: 完全退出并重新打开 ChatGPT Desktop 使新的传输模式生效。");
        }
    } else {
        state::save_mode(layout, mode)?;
        println!(
            "环境变量: {} 画像不管理 Desktop 传输环境变量（不需要 bridge 或 Desktop 环境）",
            profile.as_str()
        );
    }
    Ok(())
}

fn ensure_shared_bridge(port: u16, layout: &StateLayout) -> anyhow::Result<()> {
    match platform::bridge_listener(port, &layout.companion_bridge_pid()) {
        platform::BridgeListener::Owned(_) => Ok(()),
        platform::BridgeListener::Absent => anyhow::bail!(
            "共享 bridge 127.0.0.1:{port} 未监听——先运行 `cola companion repair` 或 `cola autostart enable`"
        ),
        platform::BridgeListener::Foreign(detail) => anyhow::bail!(
            "共享 bridge 端口 {port} 已被其他进程占用（{detail}）——停止该进程后运行 `cola companion repair`"
        ),
    }
}

async fn ensure_shared_services(
    host: platform::HostPlatform,
    port: u16,
    layout: &StateLayout,
    environment: Option<&crate::codex::discovery::Environment>,
) -> anyhow::Result<()> {
    if host.uses_bridge() {
        ensure_shared_bridge(port, layout)?;
    }
    let owned;
    let environment = match environment {
        Some(environment) => environment,
        None => {
            owned = crate::codex::discovery::Environment::from_env()?;
            &owned
        }
    };
    let discovery = crate::codex::discovery::discover(environment).await?;
    match discovery.daemon {
        crate::codex::discovery::DaemonState::Running(_) => Ok(()),
        crate::codex::discovery::DaemonState::Absent { evidence } => {
            let profile = crate::codex::installation::profile_for(environment);
            let remedy = match (&profile, &environment.desktop.runtime_error) {
                (_, Some(error)) => error.to_string(),
                (crate::codex::installation::InstallationProfile::DesktopOnly, None) => {
                    "运行 `cola companion repair`（使用 ChatGPT Desktop 内置 Codex runtime）；若上游 runtime 报 `no complete local package`，说明该 Desktop bundle 缺少完整 package 布局，需要安装独立 Codex CLI 到 PATH".to_string()
                }
                _ => "先启动 daemon（`codex app-server daemon start`）或运行 `cola companion repair`"
                    .to_string(),
            };
            anyhow::bail!(
                "Codex app-server daemon 未运行：{evidence}——{remedy}（安装画像：{}）",
                profile.as_str()
            )
        }
    }
}

async fn launch_desktop(standalone: bool) -> anyhow::Result<()> {
    let host = platform::host_platform();
    if !host.supports_desktop() {
        anyhow::bail!("{}", platform::desktop_launch_unsupported_message(host));
    }
    let desktop = crate::codex::installation::detect_desktop();
    ensure_desktop_installed(&desktop)?;
    let layout = StateLayout::default();
    let mode = if standalone {
        state::Mode::Standalone
    } else {
        state::load_mode(&layout)?
    };
    if mode == state::Mode::Shared {
        ensure_shared_services(platform::host_platform(), DEFAULT_PORT, &layout, None).await?;
        let cola_running = matches!(crate::lock_state(), crate::LockState::Held(_));
        if let Some(ack) =
            handoff_before_desktop(cola_running, &layout, crate::bridge::control::HANDOFF_TIMEOUT).await?
        {
            handoff_releases_ok(&ack)?;
            println!(
                "已通知 cola 释放空闲的 Codex 订阅：释放 {}，跳过 {}，失败 {}",
                ack.released, ack.skipped, ack.failed
            );
        }
    }
    let restarted = platform::launch_desktop(mode == state::Mode::Standalone, DEFAULT_PORT)?;
    println!(
        "已{} ChatGPT Desktop（{} 模式）",
        if restarted { "重启" } else { "启动" },
        if mode == state::Mode::Standalone {
            "standalone"
        } else {
            "shared"
        }
    );
    Ok(())
}

fn ensure_desktop_installed(desktop: &crate::codex::installation::DesktopInstallation) -> anyhow::Result<()> {
    if desktop.installed {
        return Ok(());
    }
    let reason = desktop
        .query_error
        .as_deref()
        .map(|error| format!("无法确认 ChatGPT Desktop 安装状态：{error}"))
        .unwrap_or_else(|| "ChatGPT Desktop 未安装".to_string());
    anyhow::bail!(
        "{reason}；`cola companion desktop` 只适用于安装了 ChatGPT Desktop 的机器（CLI-only 用户直接使用 cola，不需要此命令）"
    )
}

fn handoff_releases_ok(ack: &crate::bridge::control::HandoffAck) -> anyhow::Result<()> {
    if ack.failed > 0 {
        anyhow::bail!(
            "cola 报告 {} 个空闲 Codex 订阅释放失败（释放 {}，跳过 {}）；未启动 Desktop，请重试 `cola companion desktop`",
            ack.failed,
            ack.released,
            ack.skipped
        );
    }
    Ok(())
}

async fn handoff_before_desktop(
    cola_running: bool,
    layout: &StateLayout,
    timeout: std::time::Duration,
) -> anyhow::Result<Option<crate::bridge::control::HandoffAck>> {
    if !cola_running {
        return Ok(None);
    }
    crate::bridge::control::request_handoff(layout, timeout)
        .await
        .map(Some)
        .map_err(|error| {
            anyhow::anyhow!("无法通知运行中的 cola 释放映射的 Codex 订阅（未启动 Desktop）：{error}")
        })
}

fn uninstall(yes: bool) -> anyhow::Result<()> {
    match crate::stop_running_cola(yes)? {
        crate::StopOutcome::Declined => {
            println!("已取消。");
            return Ok(());
        }
        crate::StopOutcome::Stopped { pid } => println!("已停止运行中的 cola (PID {pid})。"),
        crate::StopOutcome::NotRunning => crate::companion::stop_runtime()?,
    }
    crate::autostart::run(AutostartAction::Disable { yes: true })?;
    let action = platform::env_action(state::Mode::Standalone, DEFAULT_PORT);
    platform::apply_env(&action)?;
    let layout = StateLayout::default();
    let _ = std::fs::remove_file(layout.companion_state());
    let _ = std::fs::remove_file(layout.companion_bridge_pid());
    let host = platform::host_platform();
    if host.supports_desktop() {
        println!("cola companion 已卸载：已移除自启动注册与共享环境变量。");
    } else {
        println!(
            "cola companion 已卸载：已移除自启动注册（{} 不管理 Desktop 共享环境变量；共享 Codex \
             daemon 保持运行，如需停止请运行 `codex app-server daemon stop`）。",
            host.label()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_mode_maps_to_stored_mode() {
        assert_eq!(state::Mode::from(CliMode::Shared), state::Mode::Shared);
        assert_eq!(state::Mode::from(CliMode::Standalone), state::Mode::Standalone);
    }

    fn desktop_environment(home: &std::path::Path) -> crate::codex::discovery::Environment {
        let bundled = home.join("codex.exe");
        crate::codex::discovery::Environment::at_home(home.join("codex")).with_desktop(
            crate::codex::installation::DesktopInstallation {
                installed: true,
                bundled_path: Some(bundled.clone()),
                bundled_binary: Some(bundled),
                bundled_version: Some("0.179.0".to_string()),
                ..crate::codex::installation::DesktopInstallation::default()
            },
        )
    }

    #[tokio::test]
    async fn mode_shared_refuses_a_foreign_bridge_before_writing_mode() {
        let listener = bridge::bind(0).expect("foreign listener");
        let port = listener.local_addr().unwrap().port();
        let home = tempfile::tempdir().unwrap();
        let layout = StateLayout::for_home(home.path());
        let environment = desktop_environment(home.path());
        let error = set_mode_at(
            state::Mode::Shared,
            &layout,
            port,
            Some(&environment),
            platform::HostPlatform::Windows,
        )
        .await
        .expect_err("foreign listener must refuse shared mode");
        assert!(error.to_string().contains("被其他进程占用"), "{error}");
        assert!(
            !layout.companion_state().exists(),
            "no companion.json was written for the refused mode"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mode_shared_refuses_an_absent_daemon_even_with_an_owned_bridge() {
        let listener = bridge::bind(0).expect("owned bridge listener");
        let port = listener.local_addr().unwrap().port();
        let home = tempfile::tempdir().unwrap();
        let layout = StateLayout::for_home(home.path());
        let link = home.path().join("cola");
        std::fs::copy("/bin/sh", &link).expect("copy fake cola binary");
        let mut bridge = std::process::Command::new(&link)
            .args(["-c", "read _line", "companion", "bridge"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn fake bridge");
        state::write_pid_file(&layout.companion_bridge_pid(), bridge.id() as i32).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline && !platform::is_bridge_process(bridge.id() as i32) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(platform::is_bridge_process(bridge.id() as i32));
        let codex_home = home.path().join("codex");
        std::fs::create_dir_all(&codex_home).unwrap();
        let environment = desktop_environment(home.path());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let error = loop {
            match set_mode_at(
                state::Mode::Shared,
                &layout,
                port,
                Some(&environment),
                platform::HostPlatform::Windows,
            )
            .await
            {
                Err(error) if error.to_string().contains("daemon 未运行") => break error,
                Err(_) if std::time::Instant::now() < deadline => {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                Err(error) => panic!("absent daemon must refuse shared mode: {error}"),
                Ok(()) => panic!("absent daemon must refuse shared mode"),
            }
        };
        assert!(error.to_string().contains("daemon 未运行"), "{error}");
        assert!(
            !layout.companion_state().exists(),
            "no companion.json was written without a running daemon"
        );
        let _ = bridge.kill();
        let _ = bridge.wait();
    }

    #[tokio::test]
    async fn macos_shared_mode_uses_direct_daemon_without_requiring_the_bridge() {
        let _listener = bridge::bind(0).expect("foreign listener on the Windows bridge port");
        let port = _listener.local_addr().unwrap().port();
        let home = tempfile::tempdir().unwrap();
        let layout = StateLayout::for_home(home.path());
        let environment = desktop_environment(home.path());
        let error = set_mode_at(
            state::Mode::Shared,
            &layout,
            port,
            Some(&environment),
            platform::HostPlatform::Macos,
        )
        .await
        .expect_err("absent daemon must refuse shared mode");
        let message = error.to_string();
        assert!(
            message.contains("daemon 未运行"),
            "macOS must proceed to the daemon check, not fail on the bridge port: {message}"
        );
        assert!(!message.contains("被其他进程占用"), "{message}");
    }

    #[tokio::test]
    async fn cli_only_mode_does_not_require_a_bridge_or_claim_desktop_env() {
        let listener = bridge::bind(0).expect("foreign listener");
        let port = listener.local_addr().unwrap().port();
        let home = tempfile::tempdir().unwrap();
        let layout = StateLayout::for_home(home.path());
        let cli = home.path().join("codex");
        std::fs::write(&cli, b"#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let environment = crate::codex::discovery::Environment {
            cli,
            ..crate::codex::discovery::Environment::at_home(home.path().join("codex-home"))
        };
        let profile = crate::codex::installation::profile_for(&environment);
        assert_eq!(profile.as_str(), "cli-only");
        set_mode_at(
            state::Mode::Shared,
            &layout,
            port,
            Some(&environment),
            platform::HostPlatform::Windows,
        )
        .await
        .expect("CLI-only shared mode must not require the Desktop bridge");
        assert!(layout.companion_state().exists(), "mode is saved");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn desktop_launch_refuses_on_linux_with_direct_attach_guidance() {
        let error = launch_desktop(false)
            .await
            .expect_err("Linux has no supported ChatGPT Desktop");
        let message = error.to_string();
        assert!(message.contains("Linux"), "{message}");
        assert!(message.contains("--remote"), "{message}");
        assert!(
            message.contains("codex`"),
            "guidance names the direct CLI path: {message}"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn mode_setting_refuses_on_linux_without_claiming_a_desktop_mode() {
        let error = set_mode(state::Mode::Shared)
            .await
            .expect_err("Linux has no Desktop transport mode");
        assert!(error.to_string().contains("AF_UNIX"), "{error}");
    }

    #[test]
    fn desktop_launch_explains_a_missing_desktop_as_cli_only() {
        let error = ensure_desktop_installed(&crate::codex::installation::DesktopInstallation::default())
            .expect_err("missing Desktop must refuse launch");
        let message = error.to_string();
        assert!(message.contains("ChatGPT Desktop 未安装"), "{message}");
        assert!(message.contains("CLI-only"), "{message}");
        let installed = crate::codex::installation::DesktopInstallation {
            installed: true,
            ..crate::codex::installation::DesktopInstallation::default()
        };
        ensure_desktop_installed(&installed).expect("installed Desktop launches");
    }

    #[test]
    fn desktop_refuses_a_shared_bridge_owned_by_another_process() {
        let listener = bridge::bind(0).expect("foreign listener");
        let port = listener.local_addr().unwrap().port();
        let home = tempfile::tempdir().unwrap();
        let layout = StateLayout::for_home(home.path());
        let error = ensure_shared_bridge(port, &layout).expect_err("foreign listener must refuse");
        assert!(error.to_string().contains("被其他进程占用"), "{error}");
    }

    #[tokio::test]
    async fn desktop_launch_skips_handoff_when_cola_is_absent() {
        let home = tempfile::tempdir().unwrap();
        let layout = StateLayout::for_home(home.path());
        assert!(
            handoff_before_desktop(false, &layout, std::time::Duration::from_millis(20))
                .await
                .expect("no running cola")
                .is_none(),
            "an absent cola has no subscriptions to release"
        );
    }

    #[tokio::test]
    async fn desktop_launch_hands_off_to_a_running_cola_before_spawning() {
        let home = tempfile::tempdir().unwrap();
        let layout = StateLayout::for_home(home.path());
        let responder_layout = layout.clone();
        let responder = tokio::spawn(async move {
            loop {
                let Ok(raw) = std::fs::read_to_string(responder_layout.handoff_request()) else {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    continue;
                };
                let request: crate::bridge::control::HandoffRequest =
                    serde_json::from_str(&raw).expect("request JSON");
                let ack = crate::bridge::control::HandoffAck {
                    version: request.version,
                    id: request.id,
                    released: 3,
                    skipped: 0,
                    failed: 0,
                };
                std::fs::write(
                    responder_layout.handoff_ack(),
                    serde_json::to_vec(&ack).expect("ack JSON"),
                )
                .expect("write ack");
                return ack.id;
            }
        });
        let ack = handoff_before_desktop(true, &layout, std::time::Duration::from_secs(1))
            .await
            .expect("acknowledged handoff")
            .expect("handoff ran");
        assert_eq!(ack.released, 3);
        assert_eq!(ack.id, responder.await.unwrap());
    }

    #[test]
    fn a_handoff_with_failed_releases_blocks_desktop_launch() {
        let failed = crate::bridge::control::HandoffAck {
            version: crate::bridge::control::VERSION,
            id: "h".into(),
            released: 1,
            skipped: 0,
            failed: 2,
        };
        let error = handoff_releases_ok(&failed).expect_err("failed releases block launch");
        assert!(error.to_string().contains("2 个"), "{error}");
    }

    #[test]
    fn busy_sessions_do_not_block_desktop_launch() {
        let busy = crate::bridge::control::HandoffAck {
            version: crate::bridge::control::VERSION,
            id: "h".into(),
            released: 1,
            skipped: 3,
            failed: 0,
        };
        handoff_releases_ok(&busy).expect("busy sessions do not block launch");
    }
}
