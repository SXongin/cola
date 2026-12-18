//! Bounded waits for handler, poll and transcript-read progress.

use super::*;

/// The overall deadline a test gives an observable outcome. Generous on
/// purpose: every wait polls, so it bounds a genuine regression instead of a
/// loaded runner, and costs nothing when the outcome lands. 180 s, not 60: a
/// loaded macOS CI runner can take minutes to schedule a spawned continuation.
pub(crate) const SETTLE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(180);

/// Poll `probe` every 5 ms until it yields a value; `label` names the condition
/// and is the failure message. A probe returns `Some` to finish. Bound: [`SETTLE_DEADLINE`].
pub(crate) async fn wait_for<T, F, Fut>(label: &str, mut probe: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let wait = async {
        loop {
            if let Some(value) = probe().await {
                return value;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(SETTLE_DEADLINE, wait)
        .await
        .unwrap_or_else(|_| panic!("timed out after {SETTLE_DEADLINE:?} waiting until {label}"))
}

/// Await a spawned handler by polling `is_finished`: the poll after the work
/// lands sees it, so the wait cannot lose a race a timeout would postpone.
pub(crate) async fn wait_for_handler<T>(
    handle: tokio::task::JoinHandle<T>,
    label: &str,
    within: std::time::Duration,
) -> T {
    tokio::time::timeout(
        within,
        wait_for(label, || async { handle.is_finished().then_some(()) }),
    )
    .await
    .unwrap_or_else(|_| panic!("{label} did not finish within {within:?}"));
    handle.await.expect("the handler joins")
}

/// Await `check` over every card the platform recorded (updates and sends)
/// within `within`; a timeout names the headers it saw.
pub(crate) async fn wait_for_recorded_card(
    platform: &RecordingPlatform,
    label: &str,
    within: std::time::Duration,
    check: impl Fn(&serde_json::Value) -> bool,
) {
    let headers = std::sync::Mutex::new(Vec::new());
    tokio::time::timeout(
        within,
        wait_for(label, || async {
            let mut cards = platform.updated_cards().await;
            cards.extend(platform.replied_cards().await);
            *headers.lock().unwrap() = cards.iter().map(card_header).map(str::to_string).collect();
            cards.iter().any(&check).then_some(())
        }),
    )
    .await
    .unwrap_or_else(|_| {
        let headers = headers.lock().unwrap();
        panic!("{label} never appeared within {within:?}; recorded card headers: {headers:?}")
    });
}

/// Await a recorded in-place card update satisfying `check`, or panic after
/// [`SETTLE_DEADLINE`]; `updates` selects any update or only the newest.
pub(crate) async fn wait_for_card_update(
    platform: &RecordingPlatform,
    label: &str,
    updates: CardUpdates,
    check: impl Fn(&serde_json::Value) -> bool,
) {
    wait_for_card_update_within(platform, label, SETTLE_DEADLINE, updates, check).await;
}

/// [`wait_for_card_update`] with an explicit bound: a test watching a real
/// timer caps its wait below the shared 180 s without tightening the others.
pub(crate) async fn wait_for_card_update_within(
    platform: &RecordingPlatform,
    label: &str,
    timeout: std::time::Duration,
    updates: CardUpdates,
    check: impl Fn(&serde_json::Value) -> bool,
) {
    tokio::time::timeout(
        timeout,
        wait_for(label, || async {
            let cards = platform.updated_cards().await;
            match updates {
                CardUpdates::Any => cards.iter().any(&check),
                CardUpdates::Latest => cards.last().is_some_and(&check),
            }
            .then_some(())
        }),
    )
    .await
    .unwrap_or_else(|_| panic!("card never reached {label}"));
}

/// Wait until `prompts` records `expected` submissions; on timeout name the
/// submissions seen and the Platform's texts and cards, so a refused or
/// misrouted message is visible instead of a bare deadline panic.
pub(crate) async fn wait_for_prompt_count(
    prompts: &Arc<tokio::sync::Mutex<Vec<String>>>,
    expected: usize,
    platform: &RecordingPlatform,
) {
    let wait = async {
        loop {
            if prompts.lock().await.len() >= expected {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    if tokio::time::timeout(SETTLE_DEADLINE, wait).await.is_err() {
        let prompts = prompts.lock().await.clone();
        let texts = platform.texts().await;
        let cards = platform.replied_cards().await;
        panic!(
            "timed out after {SETTLE_DEADLINE:?} waiting until {expected} prompts reach the model; \
             prompts received: {prompts:?}; platform texts: {texts:?}; replied cards: {cards:?}"
        );
    }
}

/// Wait until `backend` has served `session_id`'s transcript at least `n`
/// times — the proof-of-pass for a test whose flow (a restarted process's
/// Session Sync, the reap) reads a session the test itself never drives.
pub(crate) async fn wait_for_transcript_reads(backend: &Arc<MockBackend>, session_id: &str, n: usize) {
    wait_for(
        &format!("the flow reads {session_id}'s transcript {n} times"),
        || async {
            let reads = backend
                .transcript_calls
                .lock()
                .await
                .iter()
                .filter(|sid| sid.as_str() == session_id)
                .count();
            (reads >= n).then_some(())
        },
    )
    .await;
}

/// Wait until a background poll loop has completed `count` passes past
/// `baseline` — the load-independent replacement for "spawn, sleep, assert".
/// A flow decides inside one pass, so "no card was sent" means *that* pass
/// decided not to; a later pass is asked for only when the flow does not
/// consume the state it decided on (the external sync re-baselines a cleared
/// watermark on its next pass, so that assertion waits for exactly one).
pub(crate) async fn wait_for_poll_passes(
    passes: &std::sync::atomic::AtomicUsize,
    baseline: usize,
    count: usize,
    label: &str,
) {
    wait_for(&format!("{label} completes {count} pass(es)"), || async {
        (passes.load(std::sync::atomic::Ordering::Relaxed) >= baseline + count).then_some(())
    })
    .await;
}

/// [`wait_for_poll_passes`] for the common case: a freshly spawned loop's first
/// pass, whose counter starts at zero.
pub(crate) async fn wait_for_first_poll_pass(passes: &std::sync::atomic::AtomicUsize, label: &str) {
    wait_for_poll_passes(passes, 0, 1, label).await;
}
