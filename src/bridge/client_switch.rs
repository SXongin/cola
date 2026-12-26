//! `/client` switches the active Agent Client (ADR-0145): validate the target
//! against the current config file, run the shared target Preflight, rewrite
//! only `bridge.default_client`, clear every Pending Session, write the
//! successor announcement, and restart cola. Text and the later card flows
//! share these checks and mutations.

use std::path::Path;

use crate::bridge::handles::CommandHandles;
use crate::config::{ClientKind, Config, DEFAULT_CLIENT_ID, ThreadKey};
use crate::status::CheckStatus;

/// The outcome of validating a requested Agent Client target without mutating
/// anything.
pub(crate) enum TargetCheck {
    /// The target passed structural and Startup-viability Preflight validation.
    Ready {
        target_id: String,
        kind: ClientKind,
        /// Non-blocking Preflight warnings (e.g. a startable absent service).
        hints: Vec<String>,
    },
    /// The requested id is both what this process runs and what the config
    /// already selects: no write, no clear, no restart.
    AlreadyActive { target_id: String },
    /// Refusal text for the user; nothing was changed.
    Refused(String),
}

/// A mutation-boundary failure after validation. The message is the reply
/// text; after [`SwitchFailure::PendingClear`] the config already carries the
/// new `default_client` and there is no automatic rollback.
pub(crate) enum SwitchFailure {
    /// The target became unknown, structurally invalid, or failed Preflight
    /// when revalidated against the fresh source bytes; nothing was written.
    Refused(String),
    ConfigWrite(String),
    PendingClear(String),
}

impl SwitchFailure {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Refused(text) | Self::ConfigWrite(text) | Self::PendingClear(text) => text.clone(),
        }
    }
}

/// The configured Agent Client ids in display order: the implicit `default`
/// first, then the declared tables in `BTreeMap` (deterministic) order.
pub(crate) fn configured_client_ids(cfg: &Config) -> Vec<String> {
    std::iter::once(DEFAULT_CLIENT_ID.to_string())
        .chain(
            cfg.clients
                .keys()
                .filter(|id| id.as_str() != DEFAULT_CLIENT_ID)
                .cloned(),
        )
        .collect()
}

fn read_current_config(path: &Path) -> std::result::Result<(String, Config), String> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!(
                "⚠️ 无法切换 Agent Client：配置文件 {} 不存在。",
                path.display()
            ));
        }
        Err(error) => {
            return Err(format!("⚠️ 无法读取配置文件 {}：{error}", path.display()));
        }
    };
    let cfg: Config = toml::from_str(&content).map_err(|error: toml::de::Error| {
        format!(
            "⚠️ 无法解析配置文件 {}：TOML 解析失败：{}",
            path.display(),
            error.message()
        )
    })?;
    Ok((content, cfg))
}

fn unknown_target_text(target_id: &str, available: &[String]) -> String {
    format!(
        "⚠️ 未知的 Agent Client `{target_id}`；可用的 Agent Client：{}。",
        available.join("、")
    )
}

fn preflight_failure_text(target_id: &str, checks: &[crate::status::Check]) -> String {
    let failed: Vec<String> = checks
        .iter()
        .filter(|check| check.status == CheckStatus::Fail)
        .map(|check| format!("{}：{}", check.label, check.detail))
        .collect();
    let detail = if failed.is_empty() {
        "预检未就绪".to_string()
    } else {
        failed.join("；")
    };
    format!("⚠️ 无法切换到 Agent Client `{target_id}`：Startup-viability Preflight 未通过：{detail}")
}

/// Validate `target_id` against the supplied config bytes: shared textual
/// rewrite, full `Config` parse, `Config::active_client()`, and target
/// Preflight. Returns the candidate text, resolved kind and Warn hints; an
/// error is the user-facing refusal text and nothing was written.
async fn validate_target_content(
    handles: &CommandHandles,
    target_id: &str,
    content: &str,
) -> std::result::Result<(String, ClientKind, Vec<String>), String> {
    let (candidate, candidate_cfg, active) =
        crate::setup::default_client::prepare_bridge_default_client(&handles.config_path, content, target_id)
            .map_err(|error| format!("⚠️ 无法切换到 Agent Client `{target_id}`：{error}"))?;
    let probe = (handles.target_probe)(&candidate_cfg, target_id);
    let report =
        crate::preflight::preflight_for_target(&candidate_cfg, target_id, probe.as_deref(), false, false)
            .await;
    if !report.ready {
        return Err(preflight_failure_text(target_id, &report.checks));
    }
    let hints = report
        .checks
        .iter()
        .filter(|check| check.status == CheckStatus::Warn)
        .map(|check| format!("{}：{}", check.label, check.detail))
        .collect();
    Ok((candidate, active.kind, hints))
}

/// Validate `target_id` against the current config file without writing
/// anything: unknown ids list the configured ids, already-active is a no-op,
/// and a structurally invalid candidate or failed target Preflight refuses
/// with the offending key/check.
pub(crate) async fn check_target(handles: &CommandHandles, target_id: &str) -> TargetCheck {
    let (content, current) = match read_current_config(&handles.config_path) {
        Ok(value) => value,
        Err(text) => return TargetCheck::Refused(text),
    };
    let available = configured_client_ids(&current);
    if !available.iter().any(|id| id == target_id) {
        return TargetCheck::Refused(unknown_target_text(target_id, &available));
    }
    let selected = current
        .bridge
        .default_client
        .as_deref()
        .unwrap_or(DEFAULT_CLIENT_ID);
    // No-op only when both the running process and the file already select
    // the target: after a failed restart the process still runs the old client
    // while the file names the new one, so `/client <old>` must rewrite the
    // file back rather than treat it as already active.
    if target_id == handles.active_client_id && selected == target_id {
        return TargetCheck::AlreadyActive {
            target_id: target_id.to_string(),
        };
    }
    match validate_target_content(handles, target_id, &content).await {
        Ok((_candidate, kind, hints)) => TargetCheck::Ready {
            target_id: target_id.to_string(),
            kind,
            hints,
        },
        Err(text) => TargetCheck::Refused(text),
    }
}

/// Re-read, revalidate (including target Preflight), and atomically commit
/// `bridge.default_client` only while the source stays unchanged. A source
/// change retries the whole read/validate/Preflight/commit cycle, so the
/// committed bytes are exactly the bytes whose Preflight passed.
async fn commit_validated_target(
    handles: &CommandHandles,
    target_id: &str,
) -> std::result::Result<(), SwitchFailure> {
    for _ in 0..4 {
        let (content, _current) =
            read_current_config(&handles.config_path).map_err(SwitchFailure::Refused)?;
        let (candidate, _kind, _hints) = validate_target_content(handles, target_id, &content)
            .await
            .map_err(SwitchFailure::Refused)?;
        match crate::setup::default_client::commit_prepared_default_client(
            &handles.config_path,
            &content,
            &candidate,
        ) {
            Ok(true) => return Ok(()),
            Ok(false) => continue,
            Err(error) => {
                return Err(SwitchFailure::ConfigWrite(format!("⚠️ 无法写入配置：{error}")));
            }
        }
    }
    Err(SwitchFailure::ConfigWrite(format!(
        "⚠️ 配置文件 {} 在写入期间被其他进程持续修改；为避免覆盖，本次未改写配置，请稍后重试。",
        handles.config_path.display()
    )))
}

/// Write `bridge.default_client`, clear every Pending Session in one persisted
/// store operation, and write the successor's client-switch notice. A config
/// write failure leaves the file and Pending Sessions untouched; after a
/// successful write there is no rollback.
pub(crate) async fn prepare_successor(
    handles: &CommandHandles,
    thread_key: &ThreadKey,
    message_id: &str,
    target_id: &str,
) -> std::result::Result<(), SwitchFailure> {
    commit_validated_target(handles, target_id).await?;
    if let Err(error) = handles.flow.sessions.store.lock().await.clear_pendings() {
        return Err(SwitchFailure::PendingClear(format!(
            "⚠️ 配置已写入 `bridge.default_client = \"{target_id}\"`，但清除 Pending Session 失败：{error}；当前进程继续运行旧的 Agent Client，未重启。"
        )));
    }
    let notify = crate::bridge::command::RestartNotify::client_switch(thread_key, message_id, target_id);
    crate::bridge::command::write_restart_notify(&handles.flow.layout, &notify);
    Ok(())
}

/// Invoke the process-restart action after a successful write. Production
/// exits/re-execs; the returned text is the user-facing failure reply when the
/// successor could not be spawned (no config rollback).
pub(crate) async fn request_restart(handles: &CommandHandles) -> std::result::Result<(), String> {
    match handles.restart.restart(&handles.flow).await {
        Ok(()) => Ok(()),
        Err(error) => {
            tracing::error!("restart spawn failed: {error}");
            Err(format!(
                "⚠️ 配置已更新，但重启失败：{error}；当前进程继续运行旧的 Agent Client。"
            ))
        }
    }
}

fn switched_text(target_id: &str, kind: ClientKind, hints: &[String]) -> String {
    let mut text = format!("♻️ 正在切换到 Agent Client `{target_id}`（{kind}）并重启 cola，稍候…");
    for hint in hints {
        text.push_str(&format!("\n⚠️ {hint}"));
    }
    text
}

/// The text-command entry point for `/client <id>`.
pub(crate) async fn run_text(
    handles: &CommandHandles,
    thread_key: &ThreadKey,
    message_id: &str,
    target_id: &str,
) -> crate::error::Result<()> {
    match check_target(handles, target_id).await {
        TargetCheck::Refused(text) => {
            handles.flow.platform.reply_text(message_id, &text).await?;
        }
        TargetCheck::AlreadyActive { target_id } => {
            let text = format!(
                "ℹ️ Agent Client `{target_id}`（{}）已是当前活动项，无需切换。",
                handles.active_client_kind
            );
            handles.flow.platform.reply_text(message_id, &text).await?;
        }
        TargetCheck::Ready {
            target_id,
            kind,
            hints,
        } => match prepare_successor(handles, thread_key, message_id, &target_id).await {
            Ok(()) => {
                if let Err(error) = handles
                    .flow
                    .platform
                    .reply_text(message_id, &switched_text(&target_id, kind, &hints))
                    .await
                {
                    tracing::warn!("client switch progress reply failed: {error}");
                }
                if let Err(text) = request_restart(handles).await
                    && let Err(error) = handles.flow.platform.reply_text(message_id, &text).await
                {
                    tracing::warn!("client switch failure reply failed: {error}");
                }
            }
            Err(failure) => {
                handles
                    .flow
                    .platform
                    .reply_text(message_id, &failure.message())
                    .await?;
            }
        },
    }
    Ok(())
}

/// The command entry point for `/client [id]`: the bare form returns
/// temporary usage/help text until the selector card; the id form runs the
/// shared text switch flow.
pub(crate) async fn run_command(
    handles: &CommandHandles,
    thread_key: &ThreadKey,
    message_id: &str,
    target: Option<&str>,
) -> crate::error::Result<()> {
    match target {
        None => {
            let text = crate::bridge::command::command_help("client").unwrap_or_default();
            handles.flow.platform.reply_text(message_id, &text).await?;
            Ok(())
        }
        Some(target_id) => run_text(handles, thread_key, message_id, target_id).await,
    }
}
