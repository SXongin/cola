//! `cola stop` decisions and outcome reporting (ADR-0039).

/// Outcome of `cola stop` / the stop half of `autostart disable` (ADR-0039).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopOutcome {
    /// The running instance was stopped.
    Stopped { pid: i32 },
    /// No functionally-alive cola instance holds the Singleton Lock.
    NotRunning,
    /// The interactive user declined the confirmation.
    Declined,
}

/// Shared stop decision (ADR-0039): a decline or absent lock holder returns
/// before touching companion cleanup; an observed holder runs the companion
/// cleanup, the supervisor/PID stop, and reports the observed holder stopped
/// even when companion cleanup already reaped it.
pub(crate) fn stop_running_cola_with(
    lock: &std::path::Path,
    observed: Option<i32>,
    confirm: Option<bool>,
    stop_companion: impl FnOnce() -> anyhow::Result<()>,
    supervisor: Option<&str>,
) -> anyhow::Result<StopOutcome> {
    if confirm == Some(false) {
        return Ok(StopOutcome::Declined);
    }
    if observed.is_none() {
        return Ok(StopOutcome::NotRunning);
    }
    stop_companion()?;
    let outcome = crate::stop_running_cola_at(lock, confirm, supervisor)?;
    Ok(resolve_stop_outcome(observed, outcome))
}

/// Stopping the companion supervisor may already stop the lock-holding cola
/// (its child) before the PID path runs. The caller observed that instance
/// running, so report it as stopped rather than misleadingly "not running".
pub(crate) fn resolve_stop_outcome(observed: Option<i32>, outcome: StopOutcome) -> StopOutcome {
    match outcome {
        StopOutcome::NotRunning => observed
            .map(|pid| StopOutcome::Stopped { pid })
            .unwrap_or(StopOutcome::NotRunning),
        other => other,
    }
}

/// `cola stop`: report the outcome and exit. Exit status stays 0 for a plain
/// no-op and for a decline — only a failing stop is an error.
pub(crate) fn stop_cli(assume_yes: bool) -> anyhow::Result<()> {
    match crate::stop_running_cola(assume_yes)? {
        StopOutcome::Stopped { pid } => println!("cola 已停止（PID {pid}）。"),
        StopOutcome::NotRunning => println!("cola 未运行。"),
        StopOutcome::Declined => println!("已取消。"),
    }
    Ok(())
}
