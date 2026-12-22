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
