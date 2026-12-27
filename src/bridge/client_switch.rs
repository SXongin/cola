//! `/client` switches the active Agent Client (ADR-0145): validate the target
//! against the current config file, run the shared target Preflight, rewrite
//! only `bridge.default_client`, clear every Pending Session, write the
//! successor announcement, and restart cola. A busy cola asks for confirmation
//! first; the text command, a selector-card click and the confirmation click
//! share these checks, the [`RestartClaim`] and the mutation boundary.

use std::path::Path;

use crate::bridge::handles::CommandHandles;
use crate::bridge::restart::{RestartClaim, SwitchClaim};
use crate::config::{ClientKind, Config, DEFAULT_CLIENT_ID, ThreadKey};
use crate::feishu::card::client_switch::display_target;
use crate::status::CheckStatus;

/// The claim-contention reply shared by the text command and the click
/// surfaces: another restart or switch already owns the destructive step.
pub(crate) const CLAIM_HELD_TEXT: &str = "♻️ 已经在重启或切换 Agent Client 了，稍候…";

/// The same notice as a buttonless card body (the text copy carries the icon).
pub(crate) const CLAIM_HELD_CARD_LEAD: &str = "已经在重启或切换 Agent Client 了，稍候…";

/// Refusal when a fresh-topic declaration did not finish within the switch
/// claim's bounded drain: nothing was written, frozen, cleared or restarted.
pub(crate) const DECLARATION_BUSY_TEXT: &str =
    "⚠️ 有正在创建话题的待建会话尚未完成，这次切换没有执行；请稍后重试。";

/// Which entry point asked to switch: the text command keeps the
/// switch-back-to-running recovery when the file and process disagree, while
/// a selector-card click always treats the running process's active client as
/// the current no-op regardless of a hand-edited file. A confirmation click
/// uses this same selector-safe policy unless its card payload marks it as a
/// switch-back recovery card.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SwitchOrigin {
    Text,
    Selector,
}

/// The outcome of validating a requested Agent Client target without mutating
/// anything.
pub(crate) enum TargetCheck {
    /// The target passed structural and Startup-viability Preflight validation.
    Ready { target_id: String, kind: ClientKind },
    /// The requested id is both what this process runs and what the config
    /// already selects: no write, no clear, no restart.
    AlreadyActive { target_id: String },
    /// Refusal text for the user; nothing was changed.
    Refused(String),
}

/// A mutation-boundary failure after validation. The message is the reply
/// text; after [`SwitchFailure::PendingClear`] and [`SwitchFailure::NotifyWrite`]
/// the config already carries the new `default_client` and there is no
/// automatic rollback.
pub(crate) enum SwitchFailure {
    /// The target became unknown, structurally invalid, or failed Preflight
    /// when revalidated against the fresh source bytes; nothing was written.
    Refused(String),
    ConfigWrite(String),
    PendingClear(String),
    /// The config was written but the successor's client-switch notice could
    /// not be persisted; the process was not restarted.
    NotifyWrite(String),
}

impl SwitchFailure {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Refused(text)
            | Self::ConfigWrite(text)
            | Self::PendingClear(text)
            | Self::NotifyWrite(text) => text.clone(),
        }
    }
}

/// What a validated `/client` request should do next. `Ready` carries the held
/// claim so the caller executes and restarts without another restart or switch
/// slipping between the count and the activation; `NeedsConfirm` has already
/// released it for the click.
pub(crate) enum SwitchPlan {
    Refused(String),
    AlreadyActive {
        target_id: String,
        kind: ClientKind,
    },
    /// Another restart or switch holds the shared claim; nothing was changed.
    ClaimHeld,
    /// A restart would interrupt work; `interruption` is already rendered by
    /// the shared [`crate::bridge::restart::Interruption::sentence`].
    NeedsConfirm {
        target_id: String,
        kind: ClientKind,
        interruption: String,
        /// True only when the text command is recovering from a failed restart
        /// by switching the file back to the running active client; the
        /// confirmation payload lets its click repair the file.
        repair_file: bool,
    },
    Ready {
        target_id: String,
        claim: RestartClaim,
    },
}

/// What executing a switch under the held claim did.
pub(crate) enum SwitchExecution {
    Switched {
        target_id: String,
        kind: ClientKind,
        hints: Vec<String>,
    },
    /// The target is already what this process runs (and, for Text origin,
    /// what the file selects); nothing was written or restarted.
    AlreadyActive { target_id: String, kind: ClientKind },
    /// The execution boundary refused or failed; the message is the reply.
    Failed(SwitchFailure),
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
    let available: Vec<String> = available.iter().map(|id| display_target(id)).collect();
    format!(
        "⚠️ 未知的 Agent Client `{}`；可用的 Agent Client：{}。",
        display_target(target_id),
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
    format!(
        "❌ 无法切换到 Agent Client `{}`：Startup-viability Preflight 未通过（失败项：{detail}）",
        display_target(target_id)
    )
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
            .map_err(|error| {
                format!(
                    "⚠️ 无法切换到 Agent Client `{}`：{error}",
                    display_target(target_id)
                )
            })?;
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
        .map(|check| format!("提示（不阻止切换）：{}：{}", check.label, check.detail))
        .collect();
    Ok((candidate, active.kind, hints))
}

/// The pre-mutation check against a parsed current config: unknown ids list
/// the configured ids, an already-current target is a no-op, and everything
/// else proceeds to candidate validation.
enum CurrentTarget {
    Proceed,
    AlreadyActive { kind: ClientKind },
    Refused(String),
}

fn current_config_error_text(path: &Path, error: impl std::fmt::Display) -> String {
    format!("⚠️ 无法解析配置文件 {}：配置错误：{error}", path.display())
}

fn inspect_current_target(
    handles: &CommandHandles,
    target_id: &str,
    current: &Config,
    origin: SwitchOrigin,
) -> CurrentTarget {
    // Validate the whole parsed config (including inert client tables) before
    // any early no-op or id check, so a structural error is always refused
    // naming its offending key even when the target is already active.
    if let Err(error) = current.active_client() {
        return CurrentTarget::Refused(current_config_error_text(&handles.config_path, error));
    }
    let available = configured_client_ids(current);
    if !available.iter().any(|id| id == target_id) {
        return CurrentTarget::Refused(unknown_target_text(target_id, &available));
    }
    let selected = current
        .bridge
        .default_client
        .as_deref()
        .unwrap_or(DEFAULT_CLIENT_ID);
    // A selector-card click means "switch the running process to this client":
    // if the process already runs it, the click is a no-op no matter what a
    // hand edit wrote to `bridge.default_client`. The text command keeps its
    // recovery: after a failed restart the process still runs the old client
    // while the file names the new one, so `/client <old>` must rewrite the
    // file back rather than treat it as already active.
    let already_active =
        target_id == handles.active_client_id && (origin == SwitchOrigin::Selector || selected == target_id);
    if already_active {
        let kind = if origin == SwitchOrigin::Selector {
            handles.active_client_kind
        } else {
            current
                .active_client()
                .map(|active| active.kind)
                .unwrap_or(handles.active_client_kind)
        };
        return CurrentTarget::AlreadyActive { kind };
    }
    CurrentTarget::Proceed
}

/// Validate `target_id` against the current config file without writing
/// anything: unknown ids list the configured ids, already-active is a no-op,
/// and a structurally invalid candidate or failed target Preflight refuses
/// with the offending key/check.
pub(crate) async fn check_target(
    handles: &CommandHandles,
    target_id: &str,
    origin: SwitchOrigin,
) -> TargetCheck {
    let (content, current) = match read_current_config(&handles.config_path) {
        Ok(value) => value,
        Err(text) => return TargetCheck::Refused(text),
    };
    match inspect_current_target(handles, target_id, &current, origin) {
        CurrentTarget::Refused(text) => TargetCheck::Refused(text),
        CurrentTarget::AlreadyActive { .. } => TargetCheck::AlreadyActive {
            target_id: target_id.to_string(),
        },
        CurrentTarget::Proceed => match validate_target_content(handles, target_id, &content).await {
            Ok((_candidate, kind, _hints)) => TargetCheck::Ready {
                target_id: target_id.to_string(),
                kind,
            },
            Err(text) => TargetCheck::Refused(text),
        },
    }
}

/// The shared `/client` request flow: validate the target first (so an invalid
/// busy target never asks for confirmation), then take the shared
/// [`RestartClaim`] and count cola-wide interruption exactly as
/// `/restart-runtime` does. An unsettled submission forces confirmation rather
/// than reading as idle.
pub(crate) async fn plan_switch(
    handles: &CommandHandles,
    target_id: &str,
    origin: SwitchOrigin,
) -> SwitchPlan {
    let (target_id, kind) = match check_target(handles, target_id, origin).await {
        TargetCheck::Refused(text) => return SwitchPlan::Refused(text),
        TargetCheck::AlreadyActive { target_id } => {
            return SwitchPlan::AlreadyActive {
                target_id,
                kind: handles.active_client_kind,
            };
        }
        TargetCheck::Ready { target_id, kind } => (target_id, kind),
    };
    let claim = match RestartClaim::take_for_switch(&handles.flow).await {
        SwitchClaim::Claimed(claim) => claim,
        SwitchClaim::Held => return SwitchPlan::ClaimHeld,
        SwitchClaim::DeclarationsBusy => return SwitchPlan::Refused(DECLARATION_BUSY_TEXT.to_string()),
    };
    let mut interruption = crate::bridge::restart::count(&handles.flow).await;
    // The claim only reached the flag past a submission it could not wait for:
    // that submission is work the recount cannot prove gone, so it counts as
    // one and the switch asks first.
    if claim.unsettled() {
        interruption.submitting = interruption.submitting.max(1);
    }
    if interruption.is_empty() {
        return SwitchPlan::Ready { target_id, claim };
    }
    // Busy: release the claim while the card waits; the confirm click takes its
    // own claim and revalidates then.
    drop(claim);
    let repair_file = origin == SwitchOrigin::Text && target_id == handles.active_client_id;
    SwitchPlan::NeedsConfirm {
        target_id,
        kind,
        interruption: interruption.sentence(),
        repair_file,
    }
}

/// Re-read, revalidate (including target Preflight), and atomically commit
/// `bridge.default_client` under the held claim, then clear every Pending
/// Session in one persisted store operation and write the successor's
/// client-switch notice. A source change retries the whole read/validate/
/// Preflight/commit cycle, so the committed bytes are exactly the bytes whose
/// Preflight passed. A config write failure leaves the file and Pending
/// Sessions untouched; after a successful write there is no rollback. A
/// failed notice write is reported instead of restarting without a target.
pub(crate) async fn execute_switch_under_claim(
    handles: &CommandHandles,
    thread_key: &ThreadKey,
    message_id: &str,
    target_id: &str,
    origin: SwitchOrigin,
) -> SwitchExecution {
    for _ in 0..4 {
        let (content, current) = match read_current_config(&handles.config_path) {
            Ok(value) => value,
            Err(text) => return SwitchExecution::Failed(SwitchFailure::Refused(text)),
        };
        match inspect_current_target(handles, target_id, &current, origin) {
            CurrentTarget::Refused(text) => {
                return SwitchExecution::Failed(SwitchFailure::Refused(text));
            }
            CurrentTarget::AlreadyActive { kind } => {
                return SwitchExecution::AlreadyActive {
                    target_id: target_id.to_string(),
                    kind,
                };
            }
            CurrentTarget::Proceed => {}
        }
        let (candidate, kind, hints) = match validate_target_content(handles, target_id, &content).await {
            Ok(value) => value,
            Err(text) => return SwitchExecution::Failed(SwitchFailure::Refused(text)),
        };
        match crate::setup::default_client::commit_prepared_default_client(
            &handles.config_path,
            &content,
            &candidate,
        ) {
            Ok(true) => {
                if let Err(error) = handles.flow.sessions.store.lock().await.clear_pendings() {
                    return SwitchExecution::Failed(SwitchFailure::PendingClear(format!(
                        "⚠️ 配置已写入 `bridge.default_client = \"{}\"`，但清除 Pending Session 失败：{error}；当前进程继续运行旧的 Agent Client，未重启。",
                        display_target(target_id)
                    )));
                }
                let notify =
                    crate::bridge::command::RestartNotify::client_switch(thread_key, message_id, target_id);
                if let Err(error) =
                    crate::bridge::command::try_write_restart_notify(&handles.flow.layout, &notify)
                {
                    return SwitchExecution::Failed(SwitchFailure::NotifyWrite(format!(
                        "⚠️ 配置已写入 `bridge.default_client = \"{}\"`，但写入重启通知失败：{error}；当前进程继续运行旧的 Agent Client，未重启。",
                        display_target(target_id)
                    )));
                }
                return SwitchExecution::Switched {
                    target_id: target_id.to_string(),
                    kind,
                    hints,
                };
            }
            Ok(false) => continue,
            Err(error) => {
                return SwitchExecution::Failed(SwitchFailure::ConfigWrite(format!(
                    "⚠️ 无法写入配置：{error}"
                )));
            }
        }
    }
    SwitchExecution::Failed(SwitchFailure::ConfigWrite(format!(
        "⚠️ 配置文件 {} 在写入期间被其他进程持续修改；为避免覆盖，本次未改写配置，请稍后重试。",
        handles.config_path.display()
    )))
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

/// The no-op notice shared by the command and the confirmation click.
pub(crate) fn already_active_text(target_id: &str, kind: ClientKind) -> String {
    format!(
        "ℹ️ Agent Client `{}`（{kind}）已是当前活动项，无需切换。",
        display_target(target_id)
    )
}

fn switched_text(target_id: &str, kind: ClientKind, hints: &[String]) -> String {
    let mut text = format!(
        "♻️ 正在切换到 Agent Client `{}`（{kind}）并重启 cola，稍候…",
        display_target(target_id)
    );
    for hint in hints {
        text.push_str(&format!("\n⚠️ {hint}"));
    }
    text
}

/// The completed-switch result text on the confirmation card after the
/// restart hook accepted the request.
pub(crate) fn switched_result_text(target_id: &str, kind: ClientKind, hints: &[String]) -> String {
    let mut text = format!(
        "✅ 已切换到 Agent Client `{}`（{kind}）并重启 cola，稍候…",
        display_target(target_id)
    );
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
    match plan_switch(handles, target_id, SwitchOrigin::Text).await {
        SwitchPlan::Refused(text) => {
            handles.flow.platform.reply_text(message_id, &text).await?;
        }
        SwitchPlan::AlreadyActive { target_id, kind } => {
            handles
                .flow
                .platform
                .reply_text(message_id, &already_active_text(&target_id, kind))
                .await?;
        }
        SwitchPlan::ClaimHeld => {
            handles
                .flow
                .platform
                .reply_text(message_id, CLAIM_HELD_TEXT)
                .await?;
        }
        SwitchPlan::NeedsConfirm {
            target_id,
            kind,
            interruption,
            repair_file,
        } => {
            match crate::feishu::card::client_switch::try_build_confirm_card(
                &target_id,
                kind,
                &interruption,
                thread_key,
                repair_file,
            ) {
                Ok(card) => {
                    handles.flow.platform.reply_card(message_id, &card).await?;
                }
                Err(text) => {
                    handles.flow.platform.reply_text(message_id, &text).await?;
                }
            }
        }
        SwitchPlan::Ready { target_id, claim } => {
            let execution =
                execute_switch_under_claim(handles, thread_key, message_id, &target_id, SwitchOrigin::Text)
                    .await;
            match execution {
                SwitchExecution::Switched {
                    target_id,
                    kind,
                    hints,
                } => {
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
                SwitchExecution::AlreadyActive { target_id, kind } => {
                    handles
                        .flow
                        .platform
                        .reply_text(message_id, &already_active_text(&target_id, kind))
                        .await?;
                }
                SwitchExecution::Failed(failure) => {
                    handles
                        .flow
                        .platform
                        .reply_text(message_id, &failure.message())
                        .await?;
                }
            }
            drop(claim);
        }
    }
    Ok(())
}

/// The selector card pages for the current config file, shared by bare
/// `/client` and its pager clicks. Unreadable/malformed config or an
/// impossible card renders as an error text without touching anything.
pub(crate) fn selector_cards_for(
    handles: &CommandHandles,
    thread_key: &ThreadKey,
) -> std::result::Result<Vec<serde_json::Value>, String> {
    let (_, current) = read_current_config(&handles.config_path)?;
    let clients = current
        .configured_clients()
        .map_err(|error| current_config_error_text(&handles.config_path, error))?;
    crate::feishu::card::client_switch::build_selector_cards(
        &clients,
        &handles.active_client_id,
        handles.active_client_kind,
        thread_key,
    )
}

/// Bare `/client`: read and validate the current config file, then post the
/// selector card. An unreadable or malformed file refuses with the error and
/// posts no card.
async fn run_selector(
    handles: &CommandHandles,
    thread_key: &ThreadKey,
    message_id: &str,
) -> crate::error::Result<()> {
    let cards = match selector_cards_for(handles, thread_key) {
        Ok(cards) => cards,
        Err(text) => {
            handles.flow.platform.reply_text(message_id, &text).await?;
            return Ok(());
        }
    };
    let card = cards
        .into_iter()
        .next()
        .expect("the selector builder always returns at least one page");
    handles.flow.platform.reply_card(message_id, &card).await?;
    Ok(())
}

/// The command entry point for `/client [id]`: bare `/client` posts the
/// selector card; the id form runs the shared text switch flow.
pub(crate) async fn run_command(
    handles: &CommandHandles,
    thread_key: &ThreadKey,
    message_id: &str,
    target: Option<&str>,
) -> crate::error::Result<()> {
    match target {
        None => run_selector(handles, thread_key, message_id).await,
        Some(target_id) => run_text(handles, thread_key, message_id, target_id).await,
    }
}
