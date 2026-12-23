//! The Wake continuation (ADR-0059, ADR-0066): Session Sync renders work the
//! Backend resumed with no user message — a finished Background Task, a
//! restart, an interruption. A shell/subagent completion that lands on a
//! yielded (⏳) card resumes THAT card in place: one card per request, so the
//! retiring task's fixed entry, the resumed work and the eventual ending all
//! stay on the card the user's message opened, and no 承接 line is written.
//! Only a GENUINE resumption this chain has not handed over yet — a restart, an
//! interruption, or a shell/subagent completion on a card past its wait — opens
//! a NEW continuation card, replied to the user's message (or sent top-level
//! after a restart) and opening with the 承接 line; it carries only the work the
//! chain had not rendered. A Wake-less content diff, and a tail past a Wake the
//! chain already handed over, open no card while their card is an OPEN yielded
//! one (the chain renders the content in place, spec #602); on a card PAST its
//! wait they open exactly ONE neutral residual card (spec #602, ticket #606) —
//! never a 承接 line, never a second card. Either path ends through the single
//! settle decision: ✅ at
//! the true end, ❌ for a settled failure (the request's own in-place card keeps
//! its ordinary Continue, ADR-0066), ⏹ 已停止 for `/stop`, or the waiting yield
//! when the Wake backgrounded work of its own.
//!
//! A shell/subagent completion that lands in an already-live card leaves the
//! Background Task Ledger's fixed completion entry there instead of a receipt
//! line (ADR-0060, ticket #417); each Wake marks exactly once and a
//! restart/interrupt Wake leaves no entry at all.
//!
//! An in-place resume never notifies: a PATCH pushes nothing. Its true end
//! carries the request's ONE Completion Notice under the ordinary rules
//! (ADR-0066) — the card never sent, so it announces at its ending — while a
//! split continuation's own send was its notification, a yield back to
//! 「⏳ 等待后台任务」 is not an ending, and the restart Fresh card stays
//! notice-free because its send was the notification.
//!
//! Every test scripts the Backend's reads and injects tiny poll cadences, so no
//! test waits on a production interval.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::drain::{
    assistant, ctx, noticed, script_transcript, scripted_app, scripted_app_with, spawn_sync, spawn_turn,
    user, wait_for_card_header, wait_for_card_text,
};
use crate::backend::types::SessionStatus;
use crate::backend::{
    BackgroundTask, ContentBlock, FinishReason, MessageId, MessageRole, Part, ReasoningPart,
    SessionTranscript, ShellEnd, ShellRuntime, StepFinish, TextPart, ToolCall, ToolIdentity, ToolOutput,
    ToolStatus, TranscriptMessage, Wake, WakeSource,
};
use crate::bridge::command::STOPPED_WAITING;
use crate::bridge::test_support::*;
use crate::bridge::turn::{CardOwnership, ContinuationFacts, Turn};
use crate::feishu::card::CardState;
use crate::feishu::card::element;

/// A subagent report in its own state (OpenCode 2.3+): the child reports on
/// every idle, and a report written while its own background work runs says
/// `state="running"` (issue #599).
fn subagent_notice(child: &str, created_ms: i64, state: &str) -> Wake {
    Wake {
        id: MessageId::new(format!("msg_sub_notice_{created_ms}")),
        created_ms: Some(created_ms),
        source: WakeSource::Subagent,
        shell_id: None,
        job_id: None,
        child_id: Some(child.into()),
        state: Some(state.into()),
        label: Some("review the diff".into()),
    }
}

/// A Turn that yielded on one backgrounded subagent.
fn yielding_subagent_transcript() -> SessionTranscript {
    SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "审阅一下 diff"),
        assistant(2_000, "已经交给后台了。"),
        background_subagent_launch(2_100, "call_sub", "ses_sub", "review the diff"),
    ])
    .with_executions(vec![execution(2_500)])
    .with_background_tasks(vec![live_subagent(2_100)])
}

/// The same yielded read after the child's pending report: it resumed the
/// parent for a moment, but its own background work is still running.
fn pending_subagent_read() -> SessionTranscript {
    SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "审阅一下 diff"),
        assistant(2_000, "已经交给后台了。"),
        background_subagent_launch(2_100, "call_sub", "ses_sub", "review the diff"),
        assistant(3_100, "还在等它。"),
    ])
    .with_executions(vec![execution(2_500), execution(4_000)])
    .with_wakes(vec![subagent_notice("ses_sub", 3_000, "running")])
    .with_background_tasks(vec![live_subagent(2_100)])
}

/// The read after the child's terminal report: the task is gone and the
/// resumed work carries the real answer.
fn terminal_subagent_read() -> SessionTranscript {
    SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "审阅一下 diff"),
        assistant(2_000, "已经交给后台了。"),
        background_subagent_launch(2_100, "call_sub", "ses_sub", "review the diff"),
        assistant(3_100, "还在等它。"),
        assistant(5_100, "子任务完成了。"),
    ])
    .with_executions(vec![execution(2_500), execution(4_000), execution(6_000)])
    .with_wakes(vec![
        subagent_notice("ses_sub", 3_000, "running"),
        subagent_notice("ses_sub", 5_000, "completed"),
    ])
    .with_background_tasks(vec![])
}

/// A finished assistant turn whose newest message recorded a failure.
fn failed_assistant(created: i64, text: &str, error: &str) -> TranscriptMessage {
    let mut message = assistant(created, text);
    message.error = Some(error.into());
    message
}

/// An assistant message whose only content is a `bash` call that never
/// settles: a live `⏳` panel on the card (the panel grace's fixture).
fn assistant_with_live_tool(created: i64) -> TranscriptMessage {
    typed_message(
        &format!("msg_a_{created}"),
        MessageRole::Assistant,
        Some(created),
        vec![tool_part(
            "bash",
            "call_live",
            ToolStatus::Running,
            serde_json::json!({ "command": "sleep 600" }),
            "",
        )],
    )
}

/// A live Background Task with its own correlation ids: the shared fixture
/// names one shell, so a scenario with a SECOND live task needs its own.
fn another_background_shell(started_at: i64) -> BackgroundTask {
    BackgroundTask {
        tool: ToolIdentity {
            name: "shell".into(),
            call_id: "call_bg2".into(),
        },
        shell_id: Some("sh_bg2".into()),
        child_id: None,
        started_at: Some(started_at),
        ..Default::default()
    }
}

/// The live subagent beside the shared shell: the task that stays live across
/// the shell's completion, so an overflowing resume's continuation still has a
/// ledger row to carry (ticket #488).
fn live_subagent(started_at: i64) -> BackgroundTask {
    BackgroundTask {
        tool: ToolIdentity {
            name: "subagent".into(),
            call_id: "call_sub".into(),
        },
        shell_id: None,
        child_id: Some("ses_sub".into()),
        started_at: Some(started_at),
        ..Default::default()
    }
}

/// The settled `shell` call that moved a run to the background: the panel the
/// hosting card shows, and the launch a completion entry joins its identity
/// and duration from (by the task's own shell id).
fn background_shell_launch(created: i64, call_id: &str, shell_id: &str, command: &str) -> TranscriptMessage {
    typed_message(
        &format!("msg_launch_{call_id}"),
        MessageRole::Assistant,
        Some(created),
        vec![Part::Tool(ToolCall {
            identity: ToolIdentity {
                name: "shell".into(),
                call_id: call_id.into(),
            },
            status: ToolStatus::Completed,
            started_at: Some(created),
            input: Some(serde_json::json!({ "command": command })),
            // The background marker the run's own plugin writes: settled call,
            // run still going — what the read derives a Background Task from.
            metadata: Some(serde_json::json!({ "status": "running", "shellID": shell_id })),
            output: ToolOutput {
                raw: None,
                blocks: vec![ContentBlock::Text("moved to background".into())],
                error: None,
            },
            ..ToolCall::default()
        })],
    )
}

/// [`background_shell_launch`] for a backgrounded subagent, identified by its
/// child session.
fn background_subagent_launch(
    created: i64,
    call_id: &str,
    child_id: &str,
    description: &str,
) -> TranscriptMessage {
    typed_message(
        &format!("msg_launch_{call_id}"),
        MessageRole::Assistant,
        Some(created),
        vec![Part::Tool(ToolCall {
            identity: ToolIdentity {
                name: "subagent".into(),
                call_id: call_id.into(),
            },
            status: ToolStatus::Completed,
            started_at: Some(created),
            input: Some(serde_json::json!({ "description": description })),
            metadata: Some(serde_json::json!({ "status": "running", "sessionID": child_id })),
            output: ToolOutput {
                raw: None,
                blocks: vec![ContentBlock::Text("moved to background".into())],
                error: None,
            },
            ..ToolCall::default()
        })],
    )
}

/// The preamble every merged-entry scenario's card hosted: the anchor prompt,
/// the assistant's hand-off line, and each settled launch panel the card
/// showed. `resumed` appends the Wake's own work, when the scenario has it; the
/// two side offsets are stated once, here.
fn merged_entry_timeline(
    started: i64,
    launches: Vec<TranscriptMessage>,
    resumed: Vec<TranscriptMessage>,
) -> Vec<TranscriptMessage> {
    let mut messages = vec![
        user("msg_cola_anchor", started - 60_000, "跑一下 CI"),
        assistant(started - 30_000, "已经交给后台了。"),
    ];
    messages.extend(launches);
    messages.extend(resumed);
    messages
}

/// [`merged_entry_timeline`] with the standard backgrounded `shell` launch —
/// the shared `call_bg`/`sh_bg`/`gh run watch` fixture most merged-entry
/// scenarios host.
fn merged_shell_timeline(started: i64, resumed: Vec<TranscriptMessage>) -> Vec<TranscriptMessage> {
    merged_entry_timeline(
        started,
        vec![background_shell_launch(
            started,
            "call_bg",
            "sh_bg",
            "gh run watch",
        )],
        resumed,
    )
}

/// The wait most Wake tests start from: the shared `shell`/`sh_bg`/
/// `gh run watch` Background Task live at 2_100, whose Execution idled at
/// 2_500 — a cola Turn that yields 「⏳ 等待后台任务」 on it.
fn yielding_shell_transcript() -> SessionTranscript {
    SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "跑一下 CI"),
        assistant(2_000, "已经交给后台了。"),
    ])
    .with_executions(vec![execution(2_500)])
    .with_background_tasks(vec![background_shell(2_100)])
}

/// [`yielding_shell_transcript`]'s read after the shell's completion Wake
/// (2_900) resumed it: the same timeline plus the resumed run's own messages
/// and the Execution boundaries that run has reached — the arrived pair is
/// what makes the read decree the run's ending, one boundary only leaves it
/// running.
fn woken_shell_transcript(resumed: Vec<TranscriptMessage>, boundaries: &[i64]) -> SessionTranscript {
    let mut messages = vec![
        user("msg_cola_anchor", 1_000, "跑一下 CI"),
        assistant(2_000, "已经交给后台了。"),
    ];
    messages.extend(resumed);
    SessionTranscript::new(messages)
        .with_executions(boundaries.iter().copied().map(execution).collect())
        .with_wakes(vec![shell_wake(2_900)])
}

/// [`yielding_shell_transcript`] with the subagent beside the shell: the
/// shell's completion leaves the subagent live, so an overflowing resume's
/// continuation has a remaining live list to carry (ticket #488).
fn yielding_shell_and_subagent_transcript() -> SessionTranscript {
    SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "跑一下 CI 并审阅"),
        assistant(2_000, "已经交给后台了。"),
        background_shell_launch(2_000, "call_bg", "sh_bg", "gh run watch"),
        background_subagent_launch(2_100, "call_sub", "ses_sub", "review the diff"),
    ])
    .with_executions(vec![execution(2_500)])
    .with_background_tasks(vec![background_shell(2_100), live_subagent(2_100)])
}

/// [`yielding_shell_and_subagent_transcript`]'s read after `wake` resumed it:
/// the resumed run's own messages, the Execution boundaries it has reached, and
/// the subagent still live. The Wake's source selects the path — a shell/
/// subagent completion resumes in place, a restart/interrupt continuation
/// splits — so one fixture serves both.
fn woken_shell_and_subagent_transcript(
    wake: Wake,
    resumed: Vec<TranscriptMessage>,
    boundaries: &[i64],
) -> SessionTranscript {
    let mut messages = vec![
        user("msg_cola_anchor", 1_000, "跑一下 CI 并审阅"),
        assistant(2_000, "已经交给后台了。"),
        background_shell_launch(2_000, "call_bg", "sh_bg", "gh run watch"),
        background_subagent_launch(2_100, "call_sub", "ses_sub", "review the diff"),
    ];
    messages.extend(resumed);
    SessionTranscript::new(messages)
        .with_executions(boundaries.iter().copied().map(execution).collect())
        .with_wakes(vec![wake])
        .with_background_tasks(vec![live_subagent(2_100)])
}

/// The resumed run's own work: reasoning, a settled tool and the closing text,
/// each carrying the SERVER start time it really has. This is what a Wake
/// continuation renders after the 承接 receipt — and the element kinds the
/// live order bug put first (a receipt keyed at cola's poll moment sorts after
/// work whose server times are already in the past).
fn resumed_work(created: i64) -> TranscriptMessage {
    typed_message(
        &format!("msg_a_{created}"),
        MessageRole::Assistant,
        Some(created),
        vec![
            Part::Reasoning(ReasoningPart {
                text: "正在验证 CI 结果。".into(),
                started_at: Some(created),
            }),
            Part::Tool(ToolCall {
                identity: ToolIdentity {
                    name: "bash".into(),
                    call_id: "call_resumed".into(),
                },
                status: ToolStatus::Completed,
                started_at: Some(created),
                input: Some(serde_json::json!({ "command": "gh run watch" })),
                metadata: None,
                output: ToolOutput {
                    raw: None,
                    blocks: vec![ContentBlock::Text("workflow run 123 成功".into())],
                    error: None,
                },
                ..ToolCall::default()
            }),
            Part::Text(TextPart {
                text: "CI 通过了。".into(),
                started_at: Some(created + 1),
            }),
            Part::StepFinish(StepFinish {
                reason: FinishReason::Stop,
            }),
        ],
    )
}

/// The index of the first card BODY element whose JSON contains `needle` —
/// nested panel content included, so one reasoning/tool panel counts as the
/// one element it renders as. The continuation's element ORDER is the live
/// bug: the 承接 receipt is the card's first visible block.
fn body_index(card: &serde_json::Value, needle: &str) -> Option<usize> {
    card["body"]["elements"]
        .as_array()?
        .iter()
        .position(|element| element.to_string().contains(needle))
}

/// A resumed run long enough to overflow ONE card (7200 chars > the 6000-char
/// card text budget), so its chain must split and hand over — the Fresh
/// path's top-level continuation fixture.
fn long_resumed_work(created: i64) -> TranscriptMessage {
    typed_message(
        &format!("msg_a_{created}"),
        MessageRole::Assistant,
        Some(created),
        vec![
            Part::Text(TextPart {
                text: "很长的回答。".repeat(1_200),
                started_at: Some(created),
            }),
            Part::StepFinish(StepFinish {
                reason: FinishReason::Stop,
            }),
        ],
    )
}

/// A resumed answer that fills one card exactly: 6000 CJK chars, the card text
/// budget. The request card already carries the handoff line, so the text
/// overflows it by those few chars and the card finalizes; the continuation —
/// the text alone plus the ledger tail — fits, so the overflow produces
/// exactly ONE continuation (ticket #488's row-accounting fixture).
fn card_filling_resumed_work(created: i64) -> TranscriptMessage {
    typed_message(
        &format!("msg_a_{created}"),
        MessageRole::Assistant,
        Some(created),
        vec![
            Part::Text(TextPart {
                text: "很长的回答。".repeat(1_000),
                started_at: Some(created),
            }),
            Part::StepFinish(StepFinish {
                reason: FinishReason::Stop,
            }),
        ],
    )
}

/// The card a platform call carried, whatever kind of call it was (a sent,
/// replied or updated card) — the one match the helpers below share.
fn call_card(call: &PlatformCall) -> Option<&serde_json::Value> {
    match call {
        PlatformCall::ReplyCard { card, .. }
        | PlatformCall::SendCard { card, .. }
        | PlatformCall::UpdateMessage { card, .. } => Some(card),
        _ => None,
    }
}

/// Whether `card` is a Wake continuation card (it carries the 承接 line).
fn is_continuation(card: &serde_json::Value) -> bool {
    card_text(card).contains(WAKE_LEAD)
}

/// Await any card — sent, replied or updated — carrying `needle`. The
/// external-message path sends its notification, then renders into it in
/// place, so a test must accept either call.
pub(crate) async fn wait_for_any_card(platform: &RecordingPlatform, needle: &str) {
    wait_for(&format!("a card carries {needle:?}"), || async {
        let calls = platform.calls.lock().await;
        calls
            .iter()
            .filter_map(call_card)
            .any(|card| card_text(card).contains(needle))
            .then_some(())
    })
    .await;
}

/// Give `ses_test`'s tracked card the explicit id `om_waiting`: the harness
/// replies every card with one id, so a test that must count PATCHes per chain
/// has to name the request's own card itself.
async fn name_request_card(app: &Arc<App>) {
    Turn::set_card_message_id(&app.cards_handle(), "ses_test", "om_waiting").await;
}

/// The one Completion Notice a scenario sent: exactly one, replying to the
/// request's message (`msg_1`) — the shape every notice assertion shares. The
/// COPY stays with the scenario (已完成, 已停止, the neutral ❌ line), so the
/// helper dedupes the shape without hiding what each test pins.
async fn one_notice(platform: &RecordingPlatform) -> (String, String, Option<String>, String) {
    let mut notices = platform.completion_notices().await;
    assert_eq!(notices.len(), 1, "exactly one notice: {notices:?}");
    let notice = notices.pop().expect("asserted one notice");
    assert_eq!(notice.0, "msg_1", "it replies to the request's message");
    notice
}

/// The one-card-per-request contract (ADR-0066, #485): a Turn idles with a
/// live Background Task and yields 「⏳ 等待后台任务」; the task's completing
/// shell Wake resumes THAT card in place — **no card is posted and nothing is
/// replied to**. The retiring task's fixed entry lands on the card that hosted
/// it, the resumed work streams into the same card, and it ends ✅ there: the
/// header cycles 等待后台任务 → 🔄 继续中 → ✅, and the delivering PATCH
/// advances the durable Wake Watermark (ADR-0061) so a restart cannot re-post
/// the Wake.
#[tokio::test]
async fn a_completion_wake_resumes_the_yielded_card_in_place() {
    let _wd = test_work_dir();
    let waiting = yielding_shell_transcript();
    let (dir, app, backend, platform) = scripted_app(vec![waiting], Some(SessionStatus::Idle)).await;
    // ADR-0087: the in-place resume's terminal card reads the same
    // `session.diff` index a normal Turn does — the shared out-of-turn seam.
    backend.session_diff_available.store(true, Ordering::SeqCst);
    *backend
        .session_diff
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some(crate::backend::TurnDiff(vec![crate::backend::TurnDiffFile {
            path: "src/a.rs".into(),
            patch: String::new(),
            additions: 2,
            deletions: 1,
            status: "modified".into(),
        }]));

    Turn::run(&app.turn_handles(), ctx("ses_test", "跑一下 CI"))
        .await
        .unwrap();
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Waiting)
    );
    let posts_before = card_posts(&platform).await;
    let replies_before = platform.replied_cards().await.len();

    // The Wake resumes the Turn with real work: reasoning, a settled tool and
    // the answer, all carrying server times from the wake moment.
    let resumed_read = woken_shell_transcript(vec![resumed_work(3_100)], &[2_500, 4_000]);
    script_transcript(&backend, vec![resumed_read.clone()]).await;

    spawn_sync(&app);
    wait_for_card_update(
        &platform,
        "the resumed card's done state",
        CardUpdates::Latest,
        |card| card_header(card).contains("✅") && card_text(card).contains("CI 通过了。"),
    )
    .await;

    // No card was posted and nothing was replied to: the SAME card carried the
    // completion entry, the resumed work and the ending.
    assert_eq!(
        card_posts(&platform).await,
        posts_before,
        "an in-place resume posts no card: {:?}",
        platform.calls.lock().await
    );
    assert_eq!(
        platform.replied_cards().await.len(),
        replies_before,
        "an in-place resume replies to nothing: {:?}",
        platform.calls.lock().await
    );

    let last = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        card_text(&last).contains("CI 通过了。"),
        "the resumed work lands on the card the request opened: {last}"
    );
    assert!(
        card_text(&last).contains("已经交给后台了。"),
        "the resumed card keeps the request's own timeline: {last}"
    );
    // No 承接 line: the card has its context — one card per request.
    assert!(
        !card_text(&last).contains(WAKE_LEAD),
        "an in-place resume writes no 承接 line: {last}"
    );
    // The retiring task's own entry, exactly once, ahead of the work it
    // announces, and its live row gone.
    assert_eq!(
        card_text(&last).matches("shell 完成").count(),
        1,
        "exactly one completion entry: {last}"
    );
    let entry = body_index(&last, "shell 完成").expect("the retired task's entry renders");
    let work = body_index(&last, "CI 通过了。").expect("the resumed work renders");
    assert!(
        entry < work,
        "the entry precedes the work it announces (entry@{entry}, work@{work}): {last}"
    );
    assert!(
        !card_text(&last).contains("⏳ 后台任务（"),
        "the retired task's live row is gone: {last}"
    );
    assert!(
        card_text(&last).contains("📁"),
        "the resumed card keeps the Turn Footer: {last}"
    );
    // ADR-0087: the out-of-turn (Wake) ending resolves the same terminal index
    // as a normal Turn — the shared seam, not only `finish`.
    assert!(
        card_text(&last).contains("📝 本轮期间工作区变化 · 1 files · +2 −1"),
        "the resumed terminal card carries the settle index: {last}"
    );

    // The header cycled waiting → 🔄 resuming → ✅ on that one card: the
    // resume PATCH says the task is done and the run works on.
    assert!(
        platform
            .updated_cards()
            .await
            .iter()
            .any(|card| card_header(card).contains("后台任务完成，继续处理中")),
        "the card takes the resuming header before the work streams: {:?}",
        platform.updated_cards().await
    );
    // The resumed work streamed before the ending (the ✅ was not the first
    // thing the card showed).
    assert!(
        platform
            .updated_cards()
            .await
            .iter()
            .any(|card| card_text(card).contains("CI 通过了。") && !card_header(card).contains("✅")),
        "the resumed work streams into the card before it ends: {:?}",
        platform.updated_cards().await
    );
    // A p2p turn under the long-task threshold (the default rules): the
    // in-place resume's ending is not announced — it is the same card, and the
    // card's own updates are what the operator watches.
    assert!(
        platform.completion_notices().await.is_empty(),
        "a short p2p resume sends no notice: {:?}",
        platform.calls.lock().await
    );
    // The delivering PATCH carried the entry, so the durable Wake Watermark
    // advanced (ADR-0061): a restart cannot re-post this Wake.
    assert_eq!(
        app.cards_handle()
            .chains
            .announced("ses_test")
            .map(|mark| mark.created_ms),
        Some(2_900),
        "a delivered in-place entry advances the durable Wake Watermark"
    );

    // Now RESTART: a fresh process over the same session file — so it loads the
    // durable Wake Watermark from disk — with its own Backend and no card chain
    // of its own. Its Session Sync pass decides the no-chain path, the one that
    // re-announces a Wake the in-memory record can no longer cover; the mark
    // the delivering PATCH wrote must suppress it. (Its reads are counted on
    // its OWN Backend, so "the pass ran" and "no card was posted" are separate
    // facts: a pass that decided nothing could not have posted anyway.)
    let restarted_backend = Arc::new({
        let mut mock = MockBackend::new(realistic_parts());
        mock.given_transcript("ses_test", vec![resumed_read.clone()]);
        mock.with_session_status("ses_test", Some(SessionStatus::Idle));
        mock
    });
    let restarted = Arc::new(
        App::new(
            test_config(&dir.path().join("sessions.json")),
            restarted_backend.clone(),
            platform.clone(),
        )
        .expect("the restarted app builds"),
    );
    seed_session(&restarted, "ses_test", "/work").await;
    assert!(
        !Turn::has_card(&restarted.cards_handle(), "ses_test").await,
        "a restart starts with no card chain"
    );
    assert_eq!(
        restarted
            .cards_handle()
            .chains
            .announced("ses_test")
            .map(|mark| mark.created_ms),
        Some(2_900),
        "the restarted process loads the resumed Wake's mark from disk"
    );
    let posts = card_posts(&platform).await;
    spawn_sync(&restarted);
    // The restarted process really ran its Session Sync pass over the read …
    wait_for_transcript_reads(&restarted_backend, "ses_test", 2).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    // … and posted nothing: the resumed Wake is covered by the durable mark.
    assert_eq!(
        card_posts(&platform).await,
        posts,
        "a restarted cola must not re-post the resumed Wake: {:?}",
        platform.calls.lock().await
    );
    assert!(
        continuation_sends(&platform).await.is_empty(),
        "no 承接 card is posted for a Wake the durable mark covers: {:?}",
        platform.calls.lock().await
    );
}

/// The live race (2026-10-01, `ses_f0917a54…`): the shell completed while the
/// resumed assistant message's text part was still EMPTY, so that pass rendered
/// nothing and only its yielded ledger refresh placed the completion entry —
/// the quiet-wake path — which announces the Wake. When the text fills, the
/// Wake's WORK is still unrendered, so the card must resume IN PLACE: the gate
/// reads the HANDOFF, not the announcement, and an entry a ledger refresh
/// placed is not a handoff. Nothing is posted, no 承接 line is written, the
/// resumed work lands on the request's own card, and the entry stays single.
#[tokio::test]
async fn a_completion_wake_resumes_in_place_after_its_entry_was_placed() {
    let _wd = test_work_dir();
    let waiting = yielding_shell_transcript();
    let (_dir, app, backend, platform) = scripted_app(vec![waiting], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), ctx("ses_test", "跑一下 CI"))
        .await
        .unwrap();
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Waiting)
    );
    name_request_card(&app).await;
    let posts_before = card_posts(&platform).await;

    // Read #1 — the live read: the Wake is there, the resumed run's message
    // carries an empty text part, and its Execution has no boundary yet.
    script_transcript(
        &backend,
        vec![woken_shell_transcript(vec![assistant(3_100, "")], &[2_500])],
    )
    .await;
    spawn_sync(&app);
    // The quiet path places the entry on the waiting card — nothing renders and
    // nothing is posted — and the delivering PATCH advances the durable mark.
    wait_for_card_update(
        &platform,
        "the entry on the waiting card",
        CardUpdates::Latest,
        |card| {
            card_header(card).contains("等待后台任务")
                && card_text(card).contains("🔔 shell 完成：gh run watch")
        },
    )
    .await;
    assert_eq!(
        card_posts(&platform).await,
        posts_before,
        "the quiet-wake pass posts nothing: {:?}",
        platform.calls.lock().await
    );
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Waiting),
        "no content renders, so the card keeps waiting"
    );
    assert_eq!(
        app.cards_handle()
            .chains
            .announced("ses_test")
            .map(|mark| mark.created_ms),
        Some(2_900),
        "the entry's PATCH advanced the durable Wake Watermark"
    );

    // Read #2: the text fills and the run's Execution boundary arrives.
    script_transcript(
        &backend,
        vec![woken_shell_transcript(
            vec![assistant(3_100, "CI 通过了。")],
            &[2_500, 4_000],
        )],
    )
    .await;
    wait_for_card_update(
        &platform,
        "the resumed card's ending",
        CardUpdates::Latest,
        |card| card_header(card).contains("✅") && card_text(card).contains("CI 通过了。"),
    )
    .await;

    // The resumed work landed on the SAME card: no card was posted, no 承接
    // line was written, and the entry the quiet pass placed stays single.
    assert_eq!(
        card_posts(&platform).await,
        posts_before,
        "the resume posts no card: {:?}",
        platform.calls.lock().await
    );
    let last = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        !card_text(&last).contains(WAKE_LEAD),
        "an in-place resume writes no 承接 line: {last}"
    );
    assert_eq!(
        card_text(&last).matches("shell 完成").count(),
        1,
        "the already-placed entry is not doubled: {last}"
    );
    assert!(
        card_text(&last).contains("已经交给后台了。"),
        "the resumed work joins the request's own timeline: {last}"
    );
    assert!(
        !card_text(&last).contains("⏳ 后台任务（"),
        "the retired task's live row is gone: {last}"
    );
}

/// The settled `generate_video` call that handed its work to a job (ADR-0118):
/// the job id and the saved path ride its metadata, which is how a completion
/// Wake joins the launch back for the entry's label and start clock.
fn video_job_launch(created: i64, call_id: &str, job_id: &str, path: &str) -> TranscriptMessage {
    typed_message(
        &format!("msg_launch_{call_id}"),
        MessageRole::Assistant,
        Some(created),
        vec![Part::Tool(ToolCall {
            identity: ToolIdentity {
                name: "generate_video".into(),
                call_id: call_id.into(),
            },
            status: ToolStatus::Completed,
            started_at: Some(created),
            input: Some(serde_json::json!({ "prompt": "一只猫在跑" })),
            metadata: Some(serde_json::json!({ "path": path, "jobID": job_id })),
            output: ToolOutput::default(),
            ..ToolCall::default()
        })],
    )
}

/// The live video job the read lists while it runs (ADR-0118): job-sourced,
/// with the job id as its call identity and the saved path as its label.
fn live_video_job(started_at: i64, job_id: &str, path: &str) -> BackgroundTask {
    BackgroundTask {
        tool: ToolIdentity {
            name: "video".into(),
            call_id: job_id.into(),
        },
        shell_id: None,
        child_id: None,
        started_at: Some(started_at),
        job_id: Some(job_id.into()),
        job_sourced: true,
        label: Some(path.into()),
        ..Default::default()
    }
}

/// A video completion Wake and the synthetic message it decodes from (V2's
/// `<background-result kind="video" …>`, issue #1229): the message's role is
/// V2's verbatim `synthetic`, so it is not an assistant message and no Turn
/// window carries it; its source is a job marker, so it is not a genuine
/// resumption either.
fn video_notice(created_ms: i64, job_id: &str, path: &str) -> (Wake, TranscriptMessage) {
    let text = format!(
        "<background-result kind=\"video\" id=\"{job_id}\" state=\"completed\">\n\
         Video request finished. Saved video: {path}.\n</background-result>"
    );
    (
        Wake {
            id: MessageId::new(format!("msg_wake_{created_ms}")),
            created_ms: Some(created_ms),
            source: WakeSource::Other("generate_video".into()),
            shell_id: None,
            job_id: Some(job_id.into()),
            child_id: None,
            state: Some("completed".into()),
            // The notice's own facts name the saved path (ADR-0118); decode
            // reads it from the body, else the notice's `metadata.path`.
            label: Some(path.into()),
        },
        typed_message(
            &format!("msg_wake_{created_ms}"),
            MessageRole::Other("synthetic".into()),
            Some(created_ms),
            vec![text_part(&text)],
        ),
    )
}

/// A Code Mode `execute` part whose nested call started the job (issue #1231's
/// live shape): there is NO top-level `generate_video` part, and the `execute`
/// metadata carries only its nested `toolCalls`, so the job cannot be joined by
/// `metadata.jobID` the way a direct generation can.
fn codemode_execute_with_nested_video(created: i64, call_id: &str) -> TranscriptMessage {
    typed_message(
        &format!("msg_launch_{call_id}"),
        MessageRole::Assistant,
        Some(created),
        vec![Part::Tool(ToolCall {
            identity: ToolIdentity {
                name: "execute".into(),
                call_id: call_id.into(),
            },
            status: ToolStatus::Completed,
            started_at: Some(created),
            input: Some(serde_json::json!({
                "code": "const video = await generate_video({ prompt: '一只猫在跑' })"
            })),
            metadata: Some(serde_json::json!({
                "toolCalls": [{
                    "tool": "generate_video",
                    "status": "completed",
                    "input": { "prompt": "一只猫在跑" }
                }],
                "truncated": false
            })),
            output: ToolOutput::default(),
            ..ToolCall::default()
        })],
    )
}

/// Issue #1229: a background-result notice is the Wake's OWN content, so it must
/// count as unrendered content in the Wake decision even when no assistant
/// message follows it. The card yields 「⏳ 等待后台任务」 on the live video job;
/// the notice then lands alone (the model is idle, the next user message starts a
/// new Turn) and the card must render the `🔔 video 完成` entry and settle —
/// today the Wake step reads only `turn_for_user` (assistant messages), finds
/// nothing, and the notice is dropped.
#[tokio::test]
async fn a_job_notice_with_no_assistant_follow_up_renders_on_the_yielded_card() {
    const JOB: &str = "video_job_1";
    const PATH: &str = "/tmp/out/live.mp4";
    let _wd = test_work_dir();
    let yielding = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "生成一个视频"),
        assistant(2_000, "已经交给后台了。"),
        video_job_launch(1_500, "call_vid", JOB, PATH),
    ])
    .with_executions(vec![execution(2_500)])
    .with_background_tasks(vec![live_video_job(1_500, JOB, PATH)]);
    let (_dir, app, backend, platform) = scripted_app(vec![yielding], Some(SessionStatus::Idle)).await;

    Turn::run(&app.turn_handles(), ctx("ses_test", "生成一个视频"))
        .await
        .unwrap();
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Waiting),
        "the live video job yields the card"
    );
    let posts_before = card_posts(&platform).await;

    // The notice arrives with NO assistant message after it; the run's own idle
    // boundary (3_500) answers the Wake, so this read holds the true end.
    let (wake, notice) = video_notice(2_900, JOB, PATH);
    let woken = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "生成一个视频"),
        assistant(2_000, "已经交给后台了。"),
        video_job_launch(1_500, "call_vid", JOB, PATH),
        notice,
    ])
    .with_executions(vec![execution(2_500), execution(3_500)])
    .with_wakes(vec![wake]);
    script_transcript(&backend, vec![woken]).await;

    spawn_sync(&app);
    wait_for_card_update(
        &platform,
        "the video notice on a settled card",
        CardUpdates::Latest,
        |card| card_header(card).contains("✅") && card_text(card).contains("video 完成"),
    )
    .await;

    // The notice landed on the request's own card — in place, no second card
    // and no 承接 line — and it names the saved path once.
    assert_eq!(
        card_posts(&platform).await,
        posts_before,
        "the notice resumes the yielded card in place: {:?}",
        platform.calls.lock().await
    );
    let last = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        card_text(&last).contains(PATH),
        "the completion entry names the saved path: {last}"
    );
    assert_eq!(
        card_text(&last).matches("video 完成").count(),
        1,
        "exactly one completion entry: {last}"
    );
    assert!(
        !card_text(&last).contains(WAKE_LEAD),
        "a job notice is not a genuine resumption: no 承接 line: {last}"
    );
    assert!(
        !card_text(&last).contains("⏳ 后台任务（"),
        "the retired job's live row is gone: {last}"
    );
    // The notice's OWN content is what the Wake decision must see: the card
    // takes the resuming header before it settles, exactly as a completion
    // Wake's resume does (#1229). Without it the notice only ever renders
    // through a ledger-refresh tick that may never come before the next Turn
    // collects the card.
    assert!(
        platform
            .updated_cards()
            .await
            .iter()
            .any(|card| card_header(card).contains("后台任务完成，继续处理中")),
        "the notice resumes the yielded card before it settles: {:?}",
        platform.updated_cards().await
    );
}

/// Issue #1231: a video job started INSIDE Code Mode leaves no top-level launch
/// part — the `execute` metadata carries only its nested `toolCalls` — so the
/// completion entry's label must come from the notice's own saved path instead
/// of degrading to the job id.
#[tokio::test]
async fn a_video_started_inside_codemode_names_its_saved_path_on_the_entry() {
    const JOB: &str = "video_nested_1";
    const PATH: &str = "/tmp/out/nested.mp4";
    let _wd = test_work_dir();
    let yielding = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "拍一个视频"),
        assistant(2_000, "已经交给后台了。"),
        codemode_execute_with_nested_video(1_500, "call_exec"),
    ])
    .with_executions(vec![execution(2_500)])
    .with_background_tasks(vec![live_video_job(1_500, JOB, PATH)]);
    let (_dir, app, backend, platform) = scripted_app(vec![yielding], Some(SessionStatus::Idle)).await;

    Turn::run(&app.turn_handles(), ctx("ses_test", "拍一个视频"))
        .await
        .unwrap();
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Waiting),
        "the live video job yields the card"
    );

    // The notice's own facts name the saved path (decode's arm, pinned in
    // `opencode::v2::wire`); this read carries no launch part that could join
    // the job by `metadata.jobID`.
    let (wake, notice) = video_notice(2_900, JOB, PATH);
    let woken = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "拍一个视频"),
        assistant(2_000, "已经交给后台了。"),
        codemode_execute_with_nested_video(1_500, "call_exec"),
        notice,
    ])
    .with_executions(vec![execution(2_500), execution(3_500)])
    .with_wakes(vec![wake]);
    script_transcript(&backend, vec![woken]).await;

    spawn_sync(&app);
    wait_for_card_update(
        &platform,
        "the nested video's completion entry",
        CardUpdates::Latest,
        |card| card_header(card).contains("✅") && card_text(card).contains(&format!("video 完成：{PATH}")),
    )
    .await;

    let last = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        card_text(&last).contains(&format!("🔔 video 完成：{PATH}")),
        "the entry names the saved path, not the job id: {last}"
    );
    assert_eq!(
        card_text(&last).matches("video 完成").count(),
        1,
        "exactly one completion entry: {last}"
    );
}

/// Issue #1229 when the notice lands after the card already ended ✅ (the Turn
/// settled before the job finished): the chain's RESIDUAL floor takes it — the
/// completion entry rides the outgoing card's finalize handover and the chain
/// posts its one neutral「📄 还有更新」card, exactly as a Wake-less tail does.
/// Pre-fix the Wake step saw no new Turn content and an ended card admits no
/// ledger refresh, so the chain did nothing at all and the notice was dropped.
#[tokio::test]
async fn a_job_notice_after_the_card_ended_is_still_rendered() {
    const JOB: &str = "video_job_9";
    const PATH: &str = "/tmp/out/late.mp4";
    let _wd = test_work_dir();
    let settled = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "生成一个视频"),
        assistant(2_000, "已经交给后台了。"),
        video_job_launch(1_500, "call_late", JOB, PATH),
    ])
    .with_executions(vec![execution(2_500)]);
    let (_dir, app, backend, platform) = scripted_app(vec![settled], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), ctx("ses_test", "生成一个视频"))
        .await
        .unwrap();
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Done),
        "the control: the Turn's card ended ✅ before the job finished"
    );

    let (wake, notice) = video_notice(3_900, JOB, PATH);
    let late = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "生成一个视频"),
        assistant(2_000, "已经交给后台了。"),
        video_job_launch(1_500, "call_late", JOB, PATH),
        notice,
    ])
    .with_executions(vec![execution(2_500), execution(4_500)])
    .with_wakes(vec![wake]);
    script_transcript(&backend, vec![late]).await;

    spawn_sync(&app);
    wait_for_any_card(&platform, "video 完成：/tmp/out/late.mp4").await;

    let mut posted = platform.sent_cards().await;
    posted.extend(platform.replied_cards().await);
    posted.extend(platform.updated_cards().await);
    assert!(
        posted.iter().any(|card| card_text(card).contains(RESIDUAL_LEAD)),
        "the chain posts its one neutral residual card: {posted:?}"
    );
    assert!(
        posted
            .iter()
            .any(|card| card_text(card).contains("video 完成：/tmp/out/late.mp4")),
        "the notice's completion entry is rendered, never dropped: {posted:?}"
    );
    assert!(
        !posted.iter().any(|card| card_text(card).contains(WAKE_LEAD)),
        "a job notice is not a genuine resumption: no 承接 line: {posted:?}"
    );
}

/// The handoff mark's rule, rewritten by spec #602: once a Wake's work has been
/// TAKEN OVER — here by an in-place resume — content that no new completion
/// announced is a Wake-less content diff. It renders onto the chain's own card
/// IN PLACE and never opens a second 承接 card: the receipt is pushed exactly
/// once per resumption, and a later tail must not re-open the card. The
/// announcement mark alone cannot tell the two apart (both Wakes are announced
/// by their entries); the handoff can.
#[tokio::test]
async fn a_tail_after_a_taken_over_wake_renders_in_place() {
    let _wd = test_work_dir();
    let waiting = yielding_shell_and_subagent_transcript();
    let (_dir, app, backend, platform) = scripted_app(vec![waiting], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), ctx("ses_test", "跑一下 CI 并审阅"))
        .await
        .unwrap();
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Waiting)
    );
    name_request_card(&app).await;

    // The shell's completion resumes the card in place; the subagent stays
    // live, so the resumed run yields the card back to ⏳.
    script_transcript(
        &backend,
        vec![woken_shell_and_subagent_transcript(
            shell_wake(2_900),
            vec![assistant(3_100, "CI 通过了。")],
            &[2_500, 4_000],
        )],
    )
    .await;
    spawn_sync(&app);
    wait_for_card_update(
        &platform,
        "the resumed card's wait",
        CardUpdates::Latest,
        |card| card_header(card).contains("等待后台任务") && card_text(card).contains("CI 通过了。"),
    )
    .await;
    let resumed = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        !card_text(&resumed).contains(WAKE_LEAD),
        "the completion resumes in place — the premise of the tail's rule: {resumed}"
    );
    let posts = card_posts(&platform).await;

    // A later tail, with the SAME Wake as the newest one and no new completion:
    // the Wake is this chain's already, so this is a Wake-less content diff. It
    // must render in place — no second card, no 承接 receipt.
    script_transcript(
        &backend,
        vec![woken_shell_and_subagent_transcript(
            shell_wake(2_900),
            vec![
                assistant(3_100, "CI 通过了。"),
                assistant(5_000, "收尾时补上的一段。"),
            ],
            &[2_500, 4_000],
        )],
    )
    .await;
    wait_for_card_update(
        &platform,
        "the tail rendered in place",
        CardUpdates::Latest,
        |card| card_text(card).contains("收尾时补上的一段。"),
    )
    .await;
    assert_eq!(
        card_posts(&platform).await,
        posts,
        "a tail past a taken-over Wake must not open a second card: {:?}",
        platform.calls.lock().await
    );
    assert!(
        !platform
            .updated_cards()
            .await
            .iter()
            .any(|card| card_text(card).contains(WAKE_LEAD)),
        "the chain never grew a 承接 receipt: {:?}",
        platform.calls.lock().await
    );
}

/// Acceptance 3, first half: a Wake arriving after the Turn's card already
/// ended ✅ still posts a continuation card — the ✅ card keeps its ending.
#[tokio::test]
async fn a_wake_after_a_done_card_continues_on_a_new_card() {
    let _wd = test_work_dir();
    let done = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "第一条消息"),
        assistant(2_000, "第一轮回答。"),
    ])
    .with_executions(vec![execution(2_500)]);
    let (_dir, app, backend, platform) = scripted_app(vec![done], Some(SessionStatus::Idle)).await;

    Turn::run(&app.turn_handles(), ctx("ses_test", "第一条消息"))
        .await
        .unwrap();
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Done)
    );

    // A later Wake resumes the Session with new work.
    script_transcript(
        &backend,
        vec![
            SessionTranscript::new(vec![
                user("msg_cola_anchor", 1_000, "第一条消息"),
                assistant(2_000, "第一轮回答。"),
                assistant(3_100, "合并完成。"),
            ])
            .with_executions(vec![execution(2_500), execution(4_000)])
            .with_wakes(vec![shell_wake(2_900)]),
        ],
    )
    .await;

    spawn_sync(&app);
    wait_for_card_update(
        &platform,
        "the continuation's done card",
        CardUpdates::Latest,
        |card| card_header(card).contains("✅") && card_text(card).contains("合并完成。"),
    )
    .await;

    let last = platform.updated_cards().await.last().cloned().unwrap();
    assert!(card_header(&last).contains("✅"), "{last}");
    assert!(card_text(&last).contains("合并完成。"), "{last}");
    assert!(
        !card_text(&last).contains("第一轮回答。"),
        "the continuation renders only the new work: {last}"
    );
    assert!(
        !platform
            .updated_cards()
            .await
            .iter()
            .any(|card| card_header(card).contains("继续中")),
        "a ✅ card keeps its ending; only a waiting card is restamped: {:?}",
        platform.updated_cards().await
    );
    assert!(
        platform.sent_cards().await.iter().any(is_continuation),
        "a terminal card has no live reply target: the continuation lands top-level"
    );
}

/// The absorbed-completion shape issues #1087/#1089 share: a background shell
/// launched in the Turn's own run completes WHILE that Turn is still running,
/// the runtime reports it ended (so the evidence ending suppresses the Wake's
/// own entry, #659), and the same run answers it before going idle. Returns the
/// scripted read and the task runtime's ended shell.
fn absorbed_completion() -> (SessionTranscript, Vec<(String, ShellRuntime)>) {
    let now = jiff::Timestamp::now().as_millisecond();
    // The shell this Wake completes, launched in the Turn's own run and still
    // listed live by the read (the runtime verdict is what ends it).
    let task = BackgroundTask {
        tool: ToolIdentity {
            name: "shell".into(),
            call_id: "call_bg".into(),
        },
        shell_id: Some("sh_call_bg".into()),
        child_id: None,
        started_at: Some(now - 5_000),
        ..Default::default()
    };
    let mut wake = shell_wake(2_900);
    wake.shell_id = Some("sh_call_bg".into());
    wake.job_id = Some("sh_call_bg".into());
    // The Turn's own read: the shell completed mid-run and the same run
    // answered it before going idle.
    let transcript = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "跑一下 CI"),
        background_shell_launch(1_500, "call_bg", "sh_call_bg", "gh run watch"),
        assistant(2_000, "已经交给后台了。"),
        wake_message(2_900),
        assistant(3_100, "CI 通过了。"),
    ])
    .with_executions(vec![execution(4_000)])
    .with_wakes(vec![wake])
    .with_background_tasks(vec![task]);
    let shells = vec![(
        "sh_call_bg".into(),
        ShellRuntime::Ended {
            end: ShellEnd::Exited,
            completed_at: Some(now - 1_000),
        },
    )];
    (transcript, shells)
}

/// Issue #1087: a completion Wake that lands WHILE its Turn is still running is
/// absorbed by that Turn — its work renders on the Turn's card, which then ends
/// ✅. The card showed the work, so the Wake was handed over: Session Sync's
/// Wake step owes nothing after the ending and must not re-post the work as a
/// Fresh 「🔔 已恢复执行」 card.
///
/// The runtime reports the shell ended mid-run, so the run's EVIDENCE ending is
/// recorded here and the Wake's own completion entry is the same fact twice
/// (#659) — suppressed, and with it the durable Wake Watermark (rendering the
/// work is a separate handoff, ADR-0066). That is the shape the live report
/// carries: nothing durable says "this Wake was shown", so the Wake step must
/// read the CARD's rendered scope.
#[tokio::test]
async fn a_wake_absorbed_by_a_live_turn_is_not_re_posted_after_the_card_ends() {
    let _wd = test_work_dir();
    let (absorbed, shells) = absorbed_completion();
    let (_dir, app, backend, platform) = scripted_app(vec![absorbed], Some(SessionStatus::Idle)).await;
    backend.task_runtime.lock().unwrap().shells = shells;

    Turn::run(&app.turn_handles(), ctx("ses_test", "跑一下 CI"))
        .await
        .unwrap();
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Done),
        "the Turn absorbed the Wake's work and ended ✅"
    );
    let text = card_text(platform.updated_cards().await.last().expect("the Turn's card"));
    assert_eq!(
        text.matches("CI 通过了。").count(),
        1,
        "the absorbed work renders once on the Turn's own card: {text}"
    );
    // The render that placed the work is what records the handoff — before any
    // Session Sync pass could take the floor below it. Asserting it here (not
    // only the absence of a card) pins the render walk itself: the floor in
    // `wake_continuation` re-asks the same diff, so a mark reverted from the
    // render would still leave the sync pass quiet.
    assert!(
        Turn::has_handed_over_wake(&app.cards_handle(), "ses_test", "msg_wake_2900").await,
        "the render that placed the Wake's work hands it over to the card"
    );
    let posts = card_posts(&platform).await;

    spawn_sync(&app);
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_eq!(
        card_posts(&platform).await,
        posts,
        "an absorbed Wake owes no continuation after the ending: {:?}",
        platform.calls.lock().await
    );
    assert!(
        !platform
            .updated_cards()
            .await
            .iter()
            .any(|card| card_text(card).contains(WAKE_LEAD)),
        "no 承接 card replays the work the finished card already showed: {:?}",
        platform.calls.lock().await
    );
}

/// Issue #1089: the #1087 absorption must survive a RESTART. A terminal card
/// spends its Chain Record (ADR-0063), and #659's evidence ending suppresses
/// the Wake's own entry — so nothing durable except the Session's delivered
/// frontier says the work was shown, and `handed_over_wakes` dies with the
/// process. Without that frontier the Fresh step reads the finished card's
/// work as a genuine restart continuation and re-posts it.
#[tokio::test]
async fn an_absorbed_wake_is_not_re_posted_after_a_restart() {
    let _wd = test_work_dir();
    let (absorbed, shells) = absorbed_completion();
    let (dir, app, backend, platform) = scripted_app(vec![absorbed], Some(SessionStatus::Idle)).await;
    backend.task_runtime.lock().unwrap().shells = shells;

    Turn::run(&app.turn_handles(), ctx("ses_test", "跑一下 CI"))
        .await
        .unwrap();
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Done),
        "the Turn absorbed the Wake's work and ended ✅"
    );
    let chains = &app.cards_handle().chains;
    assert!(
        chains.get("ses_test").is_none(),
        "the terminal ending spends the chain's record (ADR-0063)"
    );
    assert_eq!(
        chains.delivered("ses_test"),
        Some(MessageId::new("msg_a_3100")),
        "the released record hands its confirmed frontier to the Session"
    );
    assert!(
        chains.announced("ses_test").is_none(),
        "#659's evidence ending suppressed the Wake entry: the Watermark never covered it"
    );
    assert_eq!(
        card_posts(&platform).await,
        1,
        "the finished card is the one post this Session showed"
    );

    // A restart on the SAME store: fresh cards, fresh in-memory handoffs. The
    // delivered frontier is the only durable fact left that says the work was
    // rendered.
    let session_file = dir.path().join("sessions.json");
    let restarted_platform = Arc::new(RecordingPlatform::new());
    let restarted = Arc::new(
        App::new(
            test_config(&session_file),
            backend.clone(),
            restarted_platform.clone(),
        )
        .expect("the restarted app builds"),
    );
    assert!(
        !Turn::has_card(&restarted.cards_handle(), "ses_test").await,
        "the restart fixture has no card chain"
    );
    spawn_sync(&restarted);
    wait_for_poll_passes(
        &restarted.external.poll_passes,
        0,
        2,
        "the restarted Session Sync",
    )
    .await;

    assert_eq!(
        card_posts(&restarted_platform).await,
        0,
        "the delivered frontier stops the restart from re-posting the absorbed work: {:?}",
        restarted_platform.calls.lock().await
    );
    assert!(
        !restarted_platform
            .calls
            .lock()
            .await
            .iter()
            .any(|call| matches!(call, PlatformCall::UpdateMessage { .. })),
        "and it repaints no card either: {:?}",
        restarted_platform.calls.lock().await
    );
}

/// Issue #1087 is completion-scoped: a restart or interrupt Wake whose work a
/// live Turn renders is NOT handed over. ADR-0066 keeps its 承接 split, and a
/// render-walk mark would silently skip that split — the live session renders
/// the resumed work on the same card in this shape, which is exactly the case
/// the existing `restart_like_wake_on_a_waiting_card_still_splits` never
/// exercises.
#[tokio::test]
async fn a_restart_or_interrupt_wake_absorbed_by_a_live_turn_keeps_its_split() {
    for source in [WakeSource::Restart, WakeSource::Interrupt] {
        let _wd = test_work_dir();
        let mut wake = shell_wake(2_900);
        wake.source = source.clone();
        wake.label = None;
        let absorbed = SessionTranscript::new(vec![
            user("msg_cola_anchor", 1_000, "跑一下 CI"),
            assistant(2_000, "已经交给后台了。"),
            wake_message(2_900),
            assistant(3_100, "重启后继续。"),
        ])
        .with_executions(vec![execution(4_000)])
        .with_wakes(vec![wake]);
        let (_dir, app, _backend, _platform) = scripted_app(vec![absorbed], Some(SessionStatus::Idle)).await;

        Turn::run(&app.turn_handles(), ctx("ses_test", "跑一下 CI"))
            .await
            .unwrap();
        assert_eq!(
            Turn::card_state(&app.cards_handle(), "ses_test").await,
            Some(CardState::Done)
        );
        assert!(
            !Turn::has_handed_over_wake(&app.cards_handle(), "ses_test", "msg_wake_2900").await,
            "a {source:?} Wake keeps its 承接 split: the render walk must not hand it over"
        );
    }
}

/// A `/card` read replaces the terminal chain card (ADR-0100) but joins no
/// chain: a later Wake must not be read as continuing that read (its empty
/// accumulator makes every part look unrendered, and the read must never be
/// repainted). Instead the Fresh arm opens a continuation card in the main
/// chat's top level and renders the new work — never a silent drop.
#[tokio::test]
async fn a_wake_after_a_card_read_opens_a_fresh_card_in_a_main_chat() {
    let _wd = test_work_dir();
    let done = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "第一条消息"),
        assistant(2_000, "第一轮回答。"),
    ])
    .with_executions(vec![execution(2_500)]);
    let (_dir, app, backend, platform) = scripted_app(vec![done], Some(SessionStatus::Idle)).await;

    Turn::run(&app.turn_handles(), ctx("ses_test", "第一条消息"))
        .await
        .unwrap();
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Done)
    );

    // `/card`: the done chain card is replaced by the one-shot read.
    assert!(
        Turn::record_idle_card(
            &app.cards_handle(),
            "ses_test",
            "om_read",
            "msg_card",
            app.client.capabilities(),
        )
        .await,
        "the read replaces the spent chain card"
    );

    // A shell/subagent completion Wake lands after the read, with new work.
    script_transcript(
        &backend,
        vec![
            SessionTranscript::new(vec![
                user("msg_cola_anchor", 1_000, "第一条消息"),
                assistant(2_000, "第一轮回答。"),
                assistant(3_100, "后台合并完成。"),
            ])
            .with_executions(vec![execution(2_500), execution(4_000)])
            .with_wakes(vec![shell_wake(2_900)]),
        ],
    )
    .await;

    spawn_sync(&app);
    wait_for_card_update(
        &platform,
        "the continuation's done card",
        CardUpdates::Latest,
        |card| card_header(card).contains("✅") && card_text(card).contains("后台合并完成。"),
    )
    .await;

    // The read is never continued or repainted.
    let calls = platform.calls.lock().await.clone();
    assert!(
        !calls.iter().any(|call| matches!(
            call,
            crate::bridge::test_support::PlatformCall::UpdateMessage { message_id, .. }
                if message_id == "om_read"
        )),
        "the read is never repainted: {calls:?}"
    );
    // A main chat has no reply target, so the fresh card is sent top-level; the
    // run's work then streams onto it (the assertion above).
    assert!(
        !platform.sent_cards().await.is_empty(),
        "the fresh continuation reaches the chat top level: {:?}",
        platform.calls.lock().await
    );
    assert!(
        platform
            .updated_cards()
            .await
            .iter()
            .any(|card| card_text(card).contains("后台合并完成。")),
        "the fresh continuation carries the late work: {:?}",
        platform.calls.lock().await
    );
}

/// The same read-then-Wake after a `/card` in a **topic**: the Fresh arm's
/// reply target is the topic anchor, so the continuation opens there instead of
/// the split arm's silent `None`.
#[tokio::test]
async fn a_wake_after_a_card_read_opens_a_fresh_card_in_a_topic() {
    let _wd = test_work_dir();
    let done = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "第一条消息"),
        assistant(2_000, "第一轮回答。"),
    ])
    .with_executions(vec![execution(2_500)]);
    let (_dir, app, backend, platform) = scripted_app(vec![done], Some(SessionStatus::Idle)).await;

    Turn::run(&app.turn_handles(), ctx("ses_test", "第一条消息"))
        .await
        .unwrap();
    assert!(
        Turn::record_idle_card(
            &app.cards_handle(),
            "ses_test",
            "om_read",
            "msg_card",
            app.client.capabilities(),
        )
        .await,
        "the read replaces the spent chain card"
    );

    // The Session is mapped to a topic whose anchor is the takeover's line.
    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_topic".into());
    let mut entry = crate::config::SessionEntry::new(topic_key, "ses_test", "/work");
    entry.topic_anchor = Some("msg_anchor".into());
    seed_entry(&app, entry).await;

    script_transcript(
        &backend,
        vec![
            SessionTranscript::new(vec![
                user("msg_cola_anchor", 1_000, "第一条消息"),
                assistant(2_000, "第一轮回答。"),
                assistant(3_100, "后台合并完成。"),
            ])
            .with_executions(vec![execution(2_500), execution(4_000)])
            .with_wakes(vec![shell_wake(2_900)]),
        ],
    )
    .await;

    spawn_sync(&app);
    wait_for_card_update(
        &platform,
        "the continuation's done card",
        CardUpdates::Latest,
        |card| card_header(card).contains("✅") && card_text(card).contains("后台合并完成。"),
    )
    .await;

    let calls = platform.calls.lock().await.clone();
    assert!(
        !calls.iter().any(|call| matches!(
            call,
            crate::bridge::test_support::PlatformCall::UpdateMessage { message_id, .. }
                if message_id == "om_read"
        )),
        "the read is never repainted: {calls:?}"
    );
    assert!(
        platform
            .replied_cards_with_targets()
            .await
            .iter()
            .any(|(target, _)| target == "msg_anchor"),
        "the continuation opens on the topic anchor: {calls:?}"
    );
    assert!(
        platform
            .updated_cards()
            .await
            .iter()
            .any(|card| card_text(card).contains("后台合并完成。")),
        "the continuation renders the late work: {calls:?}"
    );
}

/// A **Wake-less** residual tail after `/card` must not spin the residual
/// floor (ADR-0100): the idle read joins no chain, so the Fresh gate sees no
/// Wake and decides nothing. Nothing PATCHes the read, no card opens, and no
/// per-tick WARN is emitted while the stale record (if any) waits for the next
/// Turn's `seed_orphan_delta`.
#[tokio::test]
async fn a_wake_less_tail_after_a_card_read_is_silent() {
    let _wd = test_work_dir();
    let late = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "第一条消息"),
        assistant(2_000, "第一轮回答。"),
        assistant(3_100, "收尾时补上的一段。"),
    ])
    .with_executions(vec![execution(2_500)]);
    let (_dir, app, backend, platform) = scripted_app(vec![late], Some(SessionStatus::Idle)).await;
    assert!(
        Turn::record_idle_card(
            &app.cards_handle(),
            "ses_test",
            "om_read",
            "msg_card",
            app.client.capabilities(),
        )
        .await,
        "the read is installed"
    );

    let ((), logs) = capture_logs(async {
        spawn_sync(&app);
        // Several Sync ticks: the old residual arm warned on each one.
        wait_for_transcript_reads(&backend, "ses_test", 3).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    })
    .await;

    let calls = platform.calls.lock().await.clone();
    assert!(
        !calls.iter().any(|call| matches!(
            call,
            crate::bridge::test_support::PlatformCall::UpdateMessage { message_id, .. }
                if message_id == "om_read"
        )),
        "the read is never repainted: {calls:?}"
    );
    assert_eq!(
        card_posts(&platform).await,
        0,
        "a Wake-less tail opens no card: {calls:?}"
    );
    assert_eq!(
        level_count(&logs, "wake continuation", "WARN"),
        0,
        "no per-tick wake WARN: {logs}"
    );
}

/// Acceptance 3, second half: after a simulated cola restart (no card chain in
/// memory at all) a Wake still posts a continuation card — the path is scoped
/// by the Wake's own server time, so the lost card's content is never replayed.
#[tokio::test]
async fn a_wake_after_a_restart_posts_a_continuation_card() {
    let _wd = test_work_dir();
    let resumed = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "跑一下 CI"),
        assistant(2_000, "已经交给后台了。"),
        assistant(3_100, "CI 通过了。"),
    ])
    .with_executions(vec![execution(2_500), execution(4_000)])
    .with_wakes(vec![shell_wake(2_900)]);
    let (_dir, app, _backend, platform) = scripted_app(vec![resumed], Some(SessionStatus::Idle)).await;
    assert!(
        !Turn::has_card(&app.cards_handle(), "ses_test").await,
        "the restart fixture has no card chain"
    );

    spawn_sync(&app);
    // A fresh app has no earlier card: the ✅ can only be the restart
    // continuation's, and the resumed text ties the wait to it.
    wait_for_card_update(
        &platform,
        "the restart continuation's done card",
        CardUpdates::Latest,
        |card| card_header(card).contains("✅") && card_text(card).contains("CI 通过了。"),
    )
    .await;

    let last = platform.updated_cards().await.last().cloned().unwrap();
    // The fresh arm keys the 承接 line before the Wake's own work, so it opens
    // the card here too — not only in the split path.
    assert_eq!(
        body_index(&last, WAKE_LEAD),
        Some(0),
        "the 承接 line opens the restart continuation: {last}"
    );
    assert!(card_text(&last).contains("CI 通过了。"), "{last}");
    assert!(
        !card_text(&last).contains("已经交给后台了。"),
        "the lost card's content is never replayed: {last}"
    );
    // No durable Feishu reply target survives a restart for a lobby session:
    // the continuation is sent top-level into the chat.
    assert!(
        platform.sent_cards().await.iter().any(is_continuation),
        "the restart continuation reaches the chat: {:?}",
        platform.calls.lock().await
    );
    // The Fresh card carried the 承接 line: the durable Wake Watermark
    // advanced (ADR-0061), so a later restart cannot re-post this Wake.
    assert_eq!(
        app.cards_handle()
            .chains
            .announced("ses_test")
            .map(|mark| mark.created_ms),
        Some(2_900),
        "the Fresh send advances the durable Wake Watermark"
    );
}

/// A resumed run that outgrows one card still splits (ADR-0066 keeps the size
/// split): the in-place resume renders the whole live slice on the request's
/// card, so an overflow finalizes it with the standard 「部分完成，继续中…」
/// handoff — the retiring task's entry stays on the card that hosted it — and
/// the remainder continues on a new card, which carries the REMAINING live
/// list (ADR-0060) and yields back to 「⏳ 等待后台任务」. No ledger row is lost
/// or duplicated across the two cards, and the entry never migrates onto the
/// continuation (ticket #488).
#[tokio::test]
async fn an_in_place_resume_that_overflows_still_splits() {
    let _wd = test_work_dir();
    let waiting = yielding_shell_and_subagent_transcript();
    let (_dir, app, backend, platform) = scripted_app(vec![waiting], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), ctx("ses_test", "跑一下 CI 并审阅"))
        .await
        .unwrap();
    name_request_card(&app).await;
    let posts_before = card_posts(&platform).await;

    // The resumed run's answer fills a card on its own; the subagent stays
    // live, so the continuation still has a ledger to carry.
    script_transcript(
        &backend,
        vec![woken_shell_and_subagent_transcript(
            shell_wake(2_900),
            vec![card_filling_resumed_work(3_100)],
            &[2_500, 4_000],
        )],
    )
    .await;
    spawn_sync(&app);
    // The remainder continues on a new card, which yields back to ⏳ with the
    // remaining list.
    wait_for_card_update(
        &platform,
        "the continuation's remaining list",
        CardUpdates::Latest,
        |card| {
            card_header(card).contains("等待后台任务")
                && card_text(card).contains("很长的回答。")
                && card_text(card).contains("· subagent：**review the diff**")
        },
    )
    .await;
    assert_eq!(
        card_posts(&platform).await,
        posts_before + 1,
        "an overflowing resume continues on exactly one new card: {:?}",
        platform.calls.lock().await
    );
    // The overflow's handoff is the request card's LAST PATCH — every later
    // update belongs to its successor — and it carries the standard split
    // header, the retirement's entry and the request's own timeline, but no
    // live list: the section left with the handover.
    let handover = patches_to(&platform, "om_waiting")
        .await
        .pop()
        .expect("the request's card was PATCHed");
    let handover_text = card_text(&handover);
    assert!(
        card_header(&handover).contains("部分完成，继续中"),
        "the overflowing card hands over with the standard split header: {handover}"
    );
    assert!(
        handover_text.contains("🔔 shell 完成：gh run watch") && handover_text.contains("已经交给后台了。"),
        "the entry and the request's timeline ride the finalized card: {handover}"
    );
    assert!(
        !handover_text.contains("后台任务（") && !handover_text.contains("· subagent：**review the diff**"),
        "the finalized card hands its live list — remaining row included — over: {handover}"
    );

    // The continuation carries the REMAINING row and never the retired one,
    // and no entry migrates onto it.
    let continuation = platform.updated_cards().await.last().cloned().unwrap();
    let continuation_text = card_text(&continuation);
    assert!(
        continuation_text.contains("⏳ 后台任务（1）")
            && continuation_text.contains("· subagent：**review the diff**"),
        "the continuation carries the remaining live list: {continuation}"
    );
    assert!(
        !continuation_text.contains("· shell：**gh run watch**"),
        "the retired task's row does not migrate onto the continuation: {continuation}"
    );
    assert!(
        !continuation_text.contains("shell 完成"),
        "the entry never migrates onto the continuation: {continuation}"
    );
    // Every ledger fact renders exactly once across the two cards.
    assert_across_cards([&handover, &continuation], "shell 完成", 1);
    assert_across_cards([&handover, &continuation], "· subagent：**review the diff**", 1);
    assert_across_cards([&handover, &continuation], "· shell：**gh run watch**", 0);
}

/// The mid-resume user message (ADR-0066, ADR-0043): a resumed card is LIVE
/// again — render-owned — so a message landing below it is a Supplement. The
/// chain splits at the message, the continuation replies to it with the
/// receipt, and the resumed run keeps streaming into that continuation (the
/// same chain, so the same settle loop) — never a new Turn that would strand
/// the resumed work.
#[tokio::test]
async fn a_message_during_a_resumed_run_supplements_it() {
    let _wd = test_work_dir();
    let waiting = yielding_shell_transcript();
    let (_dir, app, backend, platform) = scripted_app(vec![waiting], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), ctx("ses_test", "跑一下 CI"))
        .await
        .unwrap();
    name_request_card(&app).await;

    // The resume: the Wake's own work, its Execution not yet bounded, so the
    // resumed run stays live.
    script_transcript(
        &backend,
        vec![woken_shell_transcript(
            vec![assistant(3_100, "正在合并。")],
            &[2_500],
        )],
    )
    .await;
    spawn_sync(&app);
    wait_for_card_text(&platform, "正在合并。").await;
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Streaming),
        "the resumed run is live on the request's card"
    );

    // A message lands below it: the resumed run holds the guard, so the owned
    // chain routes it as a Supplement.
    app.handle_message(incoming(
        "msg_sup".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充一下，改用方案 B".into(),
        None,
    ))
    .await;

    // The continuation replies to the message, carries the receipt, and the
    // resumed run keeps rendering into it — the same chain, no new Turn.
    let resumed = {
        let calls = platform.calls.lock().await;
        calls
            .iter()
            .find_map(|call| match call {
                PlatformCall::ReplyCard { reply_to, card } if reply_to == "msg_sup" => Some(card.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("the supplement must split the chain at the message: {calls:?}"))
    };
    assert!(
        card_text(&resumed).contains("📨 已收到补充"),
        "the continuation carries the supplement receipt: {resumed}"
    );
    // The message was SUBMITTED into the running Session (the Supplement
    // steer), not silently absorbed: the backend received it as a prompt.
    assert!(
        backend
            .prompt_calls
            .lock()
            .await
            .iter()
            .any(|text| text == "补充一下，改用方案 B"),
        "the mid-resume message reaches the run: {:?}",
        backend.prompt_calls.lock().await
    );
    // The chain really SPLITS at the message (ADR-0043): the resumed card is
    // finalized with the standard handoff, keeping the work it already showed,
    // and the receipt rides the continuation only. The message merges into the
    // RUN — never onto the card's timeline (ADR-0066 supersedes #426's "same
    // card" shorthand: the same Turn continues, not the same Feishu message).
    let finalized = patches_to(&platform, "om_waiting")
        .await
        .pop()
        .expect("the resumed card is finalized at the split");
    assert!(
        card_header(&finalized).contains("继续中"),
        "the split finalizes the resumed card with the standard handoff: {finalized}"
    );
    assert!(
        card_text(&finalized).contains("正在合并。"),
        "the finalized card keeps the work it already showed: {finalized}"
    );
    assert!(
        !card_text(&finalized).contains("📨 已收到补充"),
        "the receipt rides the continuation only: {finalized}"
    );
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Streaming),
        "the split leaves the run live on the continuation"
    );
    assert!(
        !Turn::has_pending_split(&app.cards_handle(), "ses_test").await,
        "the split is consumed"
    );

    // The run keeps streaming into the continuation: a later read's part lands
    // on it (the harness serves one id for every card, so the receipts and the
    // new content riding ONE payload is what names it).
    script_transcript(
        &backend,
        vec![woken_shell_transcript(
            vec![
                assistant(3_100, "正在合并。"),
                assistant(3_400, "合并完成，改用方案 B 后重跑。"),
            ],
            &[2_500],
        )],
    )
    .await;
    wait_for_card_update(
        &platform,
        "the continuation's later content",
        CardUpdates::Latest,
        |card| {
            card_text(card).contains("📨 已收到补充")
                && card_text(card).contains("合并完成，改用方案 B 后重跑。")
        },
    )
    .await;
}

/// One notice (ADR-0066): the in-place resume itself never notifies — a PATCH
/// pushes nothing — and its TRUE END notifies once under the ordinary rules,
/// with the clock the request's ORIGINAL Turn start reads: here a p2p run past
/// the long-task threshold fires exactly one notice, and a resume clock
/// ("now") could not have passed it. Later Session Sync passes over the same
/// finished read send no second notice: the card is past its wait, so neither
/// the Wake step nor the quiet true end has an ending left to announce.
#[tokio::test]
async fn an_in_place_resumes_true_end_notifies_once() {
    let _wd = test_work_dir();
    let waiting = yielding_shell_transcript();
    let (_dir, app, backend, platform) = scripted_app_with(vec![waiting], Some(SessionStatus::Idle), |cfg| {
        cfg.bridge.long_task_notice = true;
    })
    .await;
    app.long_task_notice_ms.store(50, Ordering::Relaxed);
    let mut context = ctx("ses_test", "跑一下 CI");
    context.requester_open_id = Some(TEST_HOST.to_string());
    Turn::run(&app.turn_handles(), context).await.unwrap();
    assert!(!noticed(&platform).await, "the waiting yield never notifies");
    // The wait outlives the threshold: the notice's clock has to be the
    // request's original Turn start (a resume-time clock would measure ~0).
    tokio::time::sleep(Duration::from_millis(120)).await;

    script_transcript(
        &backend,
        vec![woken_shell_transcript(
            vec![assistant(3_100, "CI 通过了。")],
            &[2_500, 4_000],
        )],
    )
    .await;
    spawn_sync(&app);
    wait_for_card_update(
        &platform,
        "the resumed card's done state",
        CardUpdates::Latest,
        |card| card_header(card).contains("✅") && card_text(card).contains("CI 通过了。"),
    )
    .await;

    // The notice trails the settle PATCH in the same pass: give it the moment.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let notice = one_notice(&platform).await;
    assert!(
        notice.3.contains("已完成"),
        "the card's ✅ is what it announces: {:?}",
        notice.3
    );

    // Later Session Sync passes over the same finished read stay silent: the
    // card is past its wait (Done), so neither the Wake step nor the quiet
    // true end has an ending left to announce — the one notice stands.
    let reads = backend.transcript_calls.lock().await.len();
    wait_for_transcript_reads(&backend, "ses_test", reads + 2).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        platform.completion_notices().await.len(),
        1,
        "a later pass must not announce the true end twice"
    );
}

/// The other half of the long-task rule (ADR-0043, ADR-0066): with
/// `long_task_notice` ON but the request's original Turn start still well
/// inside the threshold, the in-place resume's ✅ stays silent — the notice is
/// for LONG tasks, not every resumed ending. A resume-time clock could not
/// make it fire either; the threshold is what refuses.
#[tokio::test]
async fn a_short_p2p_resume_true_end_stays_silent() {
    let _wd = test_work_dir();
    let waiting = yielding_shell_transcript();
    let (_dir, app, backend, platform) = scripted_app_with(vec![waiting], Some(SessionStatus::Idle), |cfg| {
        cfg.bridge.long_task_notice = true;
    })
    .await;
    // Far beyond any elapsed test time: the run is short by the clock.
    app.long_task_notice_ms.store(60_000, Ordering::Relaxed);
    let mut context = ctx("ses_test", "跑一下 CI");
    context.requester_open_id = Some(TEST_HOST.to_string());
    Turn::run(&app.turn_handles(), context).await.unwrap();

    script_transcript(
        &backend,
        vec![woken_shell_transcript(
            vec![assistant(3_100, "CI 通过了。")],
            &[2_500, 4_000],
        )],
    )
    .await;
    spawn_sync(&app);
    wait_for_card_update(
        &platform,
        "the resumed card's done state",
        CardUpdates::Latest,
        |card| card_header(card).contains("✅") && card_text(card).contains("CI 通过了。"),
    )
    .await;

    // The ending has landed; give a (wrong) announcement its moment to appear.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        platform.completion_notices().await.is_empty(),
        "a short p2p run stays silent even with the rule on: {:?}",
        platform.calls.lock().await
    );
}

/// The group opt-in on the true end (ADR-0043, ADR-0066): a group turn's
/// in-place resume ends ✅ and notifies exactly once — the resumed card is the
/// request's OWN, so it is the request's ending that announces, with the
/// ordinary 已完成 copy on the request's message.
#[tokio::test]
async fn a_group_resume_true_end_notifies_once() {
    let _wd = test_work_dir();
    let waiting = yielding_shell_transcript();
    let (_dir, app, backend, platform) = scripted_app(vec![waiting], Some(SessionStatus::Idle)).await;
    let mut context = ctx("ses_test", "跑一下 CI");
    context.is_group = true;
    context.requester_open_id = Some(TEST_HOST.to_string());
    Turn::run(&app.turn_handles(), context).await.unwrap();
    assert!(!noticed(&platform).await, "the waiting yield never notifies");

    script_transcript(
        &backend,
        vec![woken_shell_transcript(
            vec![assistant(3_100, "CI 通过了。")],
            &[2_500, 4_000],
        )],
    )
    .await;
    spawn_sync(&app);
    wait_for_card_update(
        &platform,
        "the resumed card's done state",
        CardUpdates::Latest,
        |card| card_header(card).contains("✅") && card_text(card).contains("CI 通过了。"),
    )
    .await;

    // The notice trails the settle PATCH in the same pass: give it the moment.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let notice = one_notice(&platform).await;
    assert_eq!(notice.1, TEST_HOST, "it addresses the requester");
    assert!(
        notice.3.contains("已完成"),
        "the card's ✅ is what it announces: {:?}",
        notice.3
    );
}

/// Not the true end (ADR-0066): a resumed run that ends with a Background Task
/// still live yields the card back to 「⏳ 等待后台任务」 and sends NO notice —
/// the notice belongs to the true end, and `send_completion_notice` itself
/// declines a card that is not at an ending. The turn is a group with the
/// opt-in on, so the silence is the state's, not the rules'. When the
/// remaining task then retires, the quiet true end owns the one notice.
#[tokio::test]
async fn a_resume_that_yields_back_to_waiting_sends_no_notice() {
    let _wd = test_work_dir();
    let waiting = yielding_shell_transcript();
    let (_dir, app, backend, platform) = scripted_app(vec![waiting], Some(SessionStatus::Idle)).await;
    let mut context = ctx("ses_test", "跑一下 CI");
    context.is_group = true;
    context.requester_open_id = Some(TEST_HOST.to_string());
    Turn::run(&app.turn_handles(), context).await.unwrap();

    // The resume retires the first task and backgrounds a second one: the
    // resumed run ends with that task live, so the card yields back to ⏳.
    script_transcript(
        &backend,
        vec![
            woken_shell_transcript(
                vec![
                    assistant(3_100, "CI 通过了。"),
                    background_shell_launch(3_200, "call_bg2", "sh_bg2", "再次运行"),
                ],
                &[2_500, 4_000],
            )
            .with_background_tasks(vec![another_background_shell(3_200)]),
        ],
    )
    .await;
    spawn_sync(&app);
    wait_for_card_update(
        &platform,
        "the card waiting on the second task",
        CardUpdates::Latest,
        |card| card_header(card).contains("等待后台任务") && card_text(card).contains("CI 通过了。"),
    )
    .await;
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Waiting),
        "a live task yields the resumed card back to ⏳"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        platform.completion_notices().await.is_empty(),
        "a yield back to ⏳ is not the true end: {:?}",
        platform.calls.lock().await
    );

    // The second task retires quietly (no Wake, no continuation owed): the
    // same Waiting card's read settles the true end — and THAT read announces.
    script_transcript(
        &backend,
        vec![woken_shell_transcript(
            vec![
                assistant(3_100, "CI 通过了。"),
                background_shell_launch(3_200, "call_bg2", "sh_bg2", "再次运行"),
            ],
            &[2_500, 4_000],
        )],
    )
    .await;
    wait_for_card_update(
        &platform,
        "the card's quiet true end",
        CardUpdates::Latest,
        |card| card_header(card).contains("✅") && card_text(card).contains("CI 通过了。"),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let notice = one_notice(&platform).await;
    assert!(
        notice.3.contains("已完成"),
        "the quiet true end's copy: {:?}",
        notice.3
    );
}

/// The restart Fresh card stays notice-free (ADR-0066): it was SENT, so its
/// own send was the notification, and its ending — reached through the shared
/// settle loop — must not announce a second one. The p2p long-task notice is
/// ON here, the strictest ordinary setup: an ordinary request card's ending
/// would fire, and the Fresh card still must not.
#[tokio::test]
async fn a_restart_fresh_cards_ending_sends_no_notice() {
    let _wd = test_work_dir();
    let resumed = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "跑一下 CI"),
        assistant(2_000, "已经交给后台了。"),
        assistant(3_100, "CI 通过了。"),
    ])
    .with_executions(vec![execution(2_500), execution(4_000)])
    .with_wakes(vec![shell_wake(2_900)]);
    let (_dir, app, _backend, platform) =
        scripted_app_with(vec![resumed], Some(SessionStatus::Idle), |cfg| {
            cfg.bridge.long_task_notice = true;
        })
        .await;
    app.long_task_notice_ms.store(1, Ordering::Relaxed);
    assert!(
        !Turn::has_card(&app.cards_handle(), "ses_test").await,
        "the restart fixture has no card chain"
    );

    spawn_sync(&app);
    wait_for_card_update(
        &platform,
        "the restart continuation's done card",
        CardUpdates::Latest,
        |card| card_header(card).contains("✅") && card_text(card).contains("CI 通过了。"),
    )
    .await;
    // Give the settle loop's post-stamp announcement its moment …
    tokio::time::sleep(Duration::from_millis(50)).await;
    // … and assert there was none: the Fresh card's send was the notification.
    assert!(
        platform.completion_notices().await.is_empty(),
        "a Fresh card's ending sends no notice: {:?}",
        platform.calls.lock().await
    );
}

/// The ADR-0059 boundary ADR-0066 deliberately keeps: a Wake that is NOT a
/// shell/subagent completion — a server restart, an interruption continuation —
/// does not resume a yielded card in place. The chain continues on a 承接 card
/// below the user's message, exactly as before — and the ledger handover still
/// runs (ADR-0060): the remaining live list moves to the continuation while the
/// outgoing card keeps its own timeline, and no completion entry is placed
/// (these Wakes name no task completion). `source` selects the variant; both
/// take the same decision branch.
async fn restart_like_wake_on_a_waiting_card_still_splits(source: WakeSource) {
    let _wd = test_work_dir();
    let waiting = yielding_shell_and_subagent_transcript();
    let (_dir, app, backend, platform) = scripted_app(vec![waiting], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), ctx("ses_test", "跑一下 CI 并审阅"))
        .await
        .unwrap();
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Waiting)
    );
    name_request_card(&app).await;
    let posts_before = card_posts(&platform).await;

    // The server restarted (or the run was interrupted): the Wake records
    // that, and the run resumed with real work while the subagent stays live.
    let mut wake = shell_wake(2_900);
    wake.source = source;
    wake.label = None;
    script_transcript(
        &backend,
        vec![woken_shell_and_subagent_transcript(
            wake,
            vec![assistant(3_100, "重启后继续。")],
            &[2_500, 4_000],
        )],
    )
    .await;

    spawn_sync(&app);
    // The continuation replies with the 承接 line and yields back to ⏳ with
    // the remaining live list.
    wait_for_card_update(
        &platform,
        "the restart continuation's remaining list",
        CardUpdates::Latest,
        |card| {
            card_header(card).contains("等待后台任务")
                && card_text(card).contains(WAKE_LEAD)
                && card_text(card).contains("重启后继续。")
                && card_text(card).contains("· subagent：**review the diff**")
        },
    )
    .await;

    // A NEW card carried the 承接 line and the resumed work: the yielded card
    // was not resumed in place, and exactly one continuation was posted.
    assert_eq!(
        card_posts(&platform).await,
        posts_before + 1,
        "a restart/interrupt Wake still continues on exactly one new card: {:?}",
        platform.calls.lock().await
    );
    // The yielded card's handover PATCH: the standard split header and its own
    // timeline — the live list leaves, and no entry is written.
    let handover = patches_to(&platform, "om_waiting")
        .await
        .pop()
        .expect("the yielded card is finalized at the split");
    assert!(
        card_header(&handover).contains("部分完成，继续中"),
        "the yielded card hands over with the standard split header: {handover}"
    );
    assert!(
        !card_text(&handover).contains("后台任务（")
            && !card_text(&handover).contains("· subagent：**review the diff**"),
        "the finalized card hands its live list over: {handover}"
    );

    // The continuation carries the REMAINING row and no entry: the live list
    // moved to the new card, and the entry rule stays on the card that hosted
    // the task.
    let continuation = platform.updated_cards().await.last().cloned().unwrap();
    let continuation_text = card_text(&continuation);
    assert!(
        continuation_text.contains("⏳ 后台任务（1）")
            && continuation_text.contains("· subagent：**review the diff**"),
        "the continuation carries the remaining live list: {continuation}"
    );
    assert!(
        !continuation_text.contains("· shell：**gh run watch**"),
        "the retired task's row does not migrate onto the continuation: {continuation}"
    );
    assert_across_cards([&handover, &continuation], "· subagent：**review the diff**", 1);
    assert_across_cards([&handover, &continuation], "· shell：**gh run watch**", 0);
    assert_across_cards([&handover, &continuation], "shell 完成", 0);
    assert_across_cards([&handover, &continuation], "subagent 完成", 0);
}

/// The restart source of [`restart_like_wake_on_a_waiting_card_still_splits`].
#[tokio::test]
async fn a_restart_wake_on_a_waiting_card_still_splits() {
    restart_like_wake_on_a_waiting_card_still_splits(WakeSource::Restart).await;
}

/// The interrupt source, the same branch: an interruption continuation on a
/// yielded card also splits and hands the remaining live list over.
#[tokio::test]
async fn an_interrupt_wake_on_a_waiting_card_still_splits() {
    restart_like_wake_on_a_waiting_card_still_splits(WakeSource::Interrupt).await;
}

/// The restart double-card regression (spec #602 evidence
/// `ses_ee3f19fc4ffefrgIFcTk6zV8yH`): a restart Wake opens exactly ONE
/// continuation card; content still streaming after it renders onto THAT card
/// in place, never a second 承接 card. The receipt is pushed exactly once.
#[tokio::test]
async fn a_restart_tail_stays_on_its_continuation_card() {
    let _wd = test_work_dir();
    let waiting = yielding_shell_and_subagent_transcript();
    let (_dir, app, backend, platform) = scripted_app(vec![waiting], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), ctx("ses_test", "跑一下 CI 并审阅"))
        .await
        .unwrap();
    name_request_card(&app).await;
    let posts_before = card_posts(&platform).await;

    // The restart Wake opens the continuation: a new card with the 承接 line,
    // which yields back to ⏳ on the still-live subagent.
    let mut restart = shell_wake(2_900);
    restart.source = WakeSource::Restart;
    restart.label = None;
    script_transcript(
        &backend,
        vec![woken_shell_and_subagent_transcript(
            restart.clone(),
            vec![assistant(3_100, "重启后继续。")],
            &[2_500, 4_000],
        )],
    )
    .await;
    spawn_sync(&app);
    wait_for_card_update(
        &platform,
        "the restart continuation's wait",
        CardUpdates::Latest,
        |card| {
            card_header(card).contains("等待后台任务")
                && card_text(card).contains(WAKE_LEAD)
                && card_text(card).contains("重启后继续。")
        },
    )
    .await;
    assert_eq!(
        card_posts(&platform).await,
        posts_before + 1,
        "a restart Wake opens exactly one continuation: {:?}",
        platform.calls.lock().await
    );

    // A still-streaming tail with the SAME restart Wake: it must render onto
    // the continuation card in place — no third card.
    script_transcript(
        &backend,
        vec![woken_shell_and_subagent_transcript(
            restart,
            vec![
                assistant(3_100, "重启后继续。"),
                assistant(5_000, "收尾时补上的一段。"),
            ],
            &[2_500, 4_000],
        )],
    )
    .await;
    wait_for_card_update(
        &platform,
        "the tail on the continuation card",
        CardUpdates::Latest,
        |card| card_text(card).contains("收尾时补上的一段。"),
    )
    .await;

    assert_eq!(
        card_posts(&platform).await,
        posts_before + 1,
        "a restart tail must not open a second continuation: {:?}",
        platform.calls.lock().await
    );
    // The 承接 line opened the one continuation and was never doubled.
    let last = platform.updated_cards().await.last().cloned().unwrap();
    assert_eq!(
        card_text(&last).matches(WAKE_LEAD).count(),
        1,
        "the receipt is pushed exactly once per resumption: {last}"
    );
}

/// The kept boundary, rewritten by spec #602: a Wake-less content diff has no
/// completion to name, so 「已恢复执行」 would lie — and it must not open a
/// continuation Card either. The content is the residual #606 owns; here the
/// chain opens nothing and writes no receipt.
#[tokio::test]
async fn a_wake_less_tail_on_a_waiting_card_opens_no_card() {
    let _wd = test_work_dir();
    let waiting = yielding_shell_transcript();
    let (_dir, app, backend, platform) = scripted_app(vec![waiting], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), ctx("ses_test", "跑一下 CI"))
        .await
        .unwrap();
    let posts_before = card_posts(&platform).await;

    // Content landed with no Wake recorded at all: the tail the finalized
    // read missed.
    script_transcript(
        &backend,
        vec![
            SessionTranscript::new(vec![
                user("msg_cola_anchor", 1_000, "跑一下 CI"),
                assistant(2_000, "已经交给后台了。"),
                assistant(3_100, "收尾时补上的一段。"),
            ])
            .with_executions(vec![execution(2_500), execution(4_000)])
            .with_background_tasks(vec![background_shell(2_100)]),
        ],
    )
    .await;

    spawn_sync(&app);
    // The tail renders onto the open yielded card IN PLACE — no new card, and
    // no 承接 receipt for work no Wake announced. The content is not dropped.
    wait_for_card_update(
        &platform,
        "the Wake-less tail rendered in place",
        CardUpdates::Latest,
        |card| card_text(card).contains("收尾时补上的一段。"),
    )
    .await;

    assert_eq!(
        card_posts(&platform).await,
        posts_before,
        "a Wake-less content diff must not open a continuation card: {:?}",
        platform.calls.lock().await
    );
    assert!(
        !platform
            .updated_cards()
            .await
            .iter()
            .any(|card| card_text(card).contains(WAKE_LEAD)),
        "a Wake-less diff writes no 承接 receipt: {:?}",
        platform.calls.lock().await
    );
}

/// Acceptance 4a: `/stop` during a resumed run finalizes ⏹ 已停止 — never ✅ or
/// ❌ — and its ending keeps the ordinary notice copy (ADR-0066): the in-place
/// card is the request's own, so under the group opt-in the stop announces
/// 「⏹ 已停止。」 exactly once.
#[tokio::test]
async fn a_stop_during_a_resumed_run_finalizes_stopped() {
    let _wd = test_work_dir();
    let waiting = yielding_shell_transcript();
    let (_dir, app, backend, platform) = scripted_app(vec![waiting], Some(SessionStatus::Idle)).await;
    let mut context = ctx("ses_test", "跑一下 CI");
    context.is_group = true;
    context.requester_open_id = Some(TEST_HOST.to_string());
    Turn::run(&app.turn_handles(), context).await.unwrap();
    name_request_card(&app).await;

    // The Wake's Execution has no boundary yet: the resumed run is still going
    // on the request's own card, which stays live.
    script_transcript(
        &backend,
        vec![woken_shell_transcript(
            vec![assistant(3_100, "正在合并。")],
            &[2_500],
        )],
    )
    .await;
    spawn_sync(&app);
    wait_for_card_text(&platform, "正在合并。").await;
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Streaming),
        "the resumed run is live on the request's card"
    );
    let posts_before = card_posts(&platform).await;

    send_command(&app, "/stop", "msg_stop").await;
    wait_for_card_header(&platform, "已停止").await;

    // The stop ends the RESUMED card in place: nothing is posted, and the
    // request's own card carries the terminal.
    assert_eq!(
        card_posts(&platform).await,
        posts_before,
        "the stop posts no card: {:?}",
        platform.calls.lock().await
    );
    let stopped = patches_to(&platform, "om_waiting")
        .await
        .pop()
        .expect("the resumed card is PATCHed");
    assert!(
        card_header(&stopped).contains("已停止"),
        "the resumed card takes the stop's terminal: {stopped}"
    );
    assert!(
        !card_header(&stopped).contains("✅") && !card_header(&stopped).contains("出错"),
        "a deliberate stop is its own terminal: {stopped}"
    );
    // The notice trails the stop's PATCH in the same pass: give it the moment.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let notice = one_notice(&platform).await;
    assert_eq!(
        notice.3, "⏹ 已停止。",
        "a deliberate stop keeps its ordinary copy"
    );
}

/// Failure keeps Continue on an in-place resume (ADR-0066, ADR-0120): the
/// resumed card is the REQUEST's own — it still carries its prompt, its Turn
/// anchor and its reply target — so a failed resumed run ends ❌ on it with the
/// ordinary Continue. The ❌ notice is neutral now, since it cannot promise a
/// control the card may have followed up. The notice fires once, on the
/// request's own card, per the ordinary rules.
#[tokio::test]
async fn a_failed_in_place_resume_keeps_continue() {
    let _wd = test_work_dir();
    let waiting = yielding_shell_transcript();
    let (_dir, app, backend, platform) = scripted_app(vec![waiting], Some(SessionStatus::Idle)).await;
    // A group turn with a requester: a settle notifies, so the notice's copy
    // can be read back with the card's own terminal.
    let mut context = ctx("ses_test", "跑一下 CI");
    context.is_group = true;
    context.requester_open_id = Some(TEST_HOST.to_string());
    Turn::run(&app.turn_handles(), context).await.unwrap();
    name_request_card(&app).await;
    let posts_before = card_posts(&platform).await;

    // The resumed run fails.
    script_transcript(
        &backend,
        vec![woken_shell_transcript(
            vec![failed_assistant(3_100, "失败的一步", "provider 503")],
            &[2_500, 4_000],
        )],
    )
    .await;

    spawn_sync(&app);
    wait_for_card_update(
        &platform,
        "the resumed card's error",
        CardUpdates::Latest,
        |card| card_header(card).contains("出错"),
    )
    .await;

    // The ❌ lands on the RESUMED card — the request's own — which still
    // carries its prompt and anchor, so its ordinary Continue stays actionable.
    let errored = patches_to(&platform, "om_waiting")
        .await
        .pop()
        .expect("the resumed card is PATCHed");
    assert!(
        card_header(&errored).contains("出错"),
        "the resumed card takes the failure's terminal: {errored}"
    );
    assert!(
        card_text(&errored).contains("provider 503"),
        "the settled failure reaches the resumed card: {errored}"
    );
    assert!(
        card_buttons(&errored)
            .iter()
            .any(|button| button["value"]["action"] == "continue"),
        "the request's own card keeps its Continue: {errored}"
    );
    assert_eq!(
        card_posts(&platform).await,
        posts_before,
        "the failed resume posted no card: {:?}",
        platform.calls.lock().await
    );
    let notice = one_notice(&platform).await;
    assert_eq!(
        notice.3, "❌ 上一条请求处理出错了。",
        "the notice follows the card's terminal and is neutral (ADR-0120)"
    );
}

/// The other half of the Continue rule (ADR-0059, narrowed by ADR-0066): a SPLIT
/// continuation is armed without a user prompt, so a failed resumed run on one
/// ends ❌ with NO Continue — there is no question to resume. A late Wake after
/// the card already ended ✅ is exactly the case that still splits.
#[tokio::test]
async fn a_failed_split_continuation_offers_no_continue() {
    let _wd = test_work_dir();
    let done = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "跑一下 CI"),
        assistant(2_000, "第一轮回答。"),
    ])
    .with_executions(vec![execution(2_500)]);
    let (_dir, app, backend, platform) = scripted_app(vec![done], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), ctx("ses_test", "跑一下 CI"))
        .await
        .unwrap();
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Done)
    );

    script_transcript(
        &backend,
        vec![
            SessionTranscript::new(vec![
                user("msg_cola_anchor", 1_000, "跑一下 CI"),
                assistant(2_000, "第一轮回答。"),
                failed_assistant(3_100, "失败的一步", "provider 503"),
            ])
            .with_executions(vec![execution(2_500), execution(4_000)])
            .with_wakes(vec![shell_wake(2_900)]),
        ],
    )
    .await;

    spawn_sync(&app);
    wait_for_card_update(
        &platform,
        "the continuation's error card",
        CardUpdates::Latest,
        |card| card_header(card).contains("出错") && card_text(card).contains(WAKE_LEAD),
    )
    .await;

    let last = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        card_text(&last).contains("provider 503"),
        "the settled failure reaches the continuation: {last}"
    );
    assert!(
        !card_buttons(&last)
            .iter()
            .any(|button| button["value"]["action"] == "continue"),
        "a Wake continuation offers no Continue: {last}"
    );
    assert!(
        platform.completion_notices().await.is_empty(),
        "the split continuation's own send was the notification: {:?}",
        platform.calls.lock().await
    );
}

/// The residual floor (spec #602, ticket #606): content the finalized card
/// missed — a Wake-less part the Backend wrote after the run reported idle — is
/// never dropped and never lied about. It renders on ONE neutrally-labeled
/// continuation Card (「📄 还有更新」), never a 「🔔 已恢复执行」 one, and the
/// chain logs a warning when the floor fires. The same-snapshot rule (#604)
/// makes this near-unreachable; the test pins the honest floor the wrong-but-
/// observed order used to produce.
#[tokio::test]
async fn content_a_finalized_card_missed_renders_on_a_neutral_card() {
    let _wd = test_work_dir();
    let done = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "第一条消息"),
        assistant(2_000, "第一轮回答。"),
    ])
    .with_executions(vec![execution(2_500)]);
    let (_dir, app, backend, platform) = scripted_app(vec![done], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), ctx("ses_test", "第一条消息"))
        .await
        .unwrap();
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Done)
    );
    name_request_card(&app).await;
    let posts_before = card_posts(&platform).await;

    script_transcript(
        &backend,
        vec![
            SessionTranscript::new(vec![
                user("msg_cola_anchor", 1_000, "第一条消息"),
                assistant(2_000, "第一轮回答。"),
                assistant(3_100, "收尾时补上的一段。"),
            ])
            .with_executions(vec![execution(2_500), execution(4_000)]),
        ],
    )
    .await;

    let ((), logs) = capture_logs(async {
        spawn_sync(&app);
        // The neutral continuation posts carrying its receipt; the missed tail
        // then streams into that same card and ends ✅ there.
        wait_for_card_update(&platform, "the neutral residual card", CardUpdates::Any, |card| {
            card_text(card).contains(RESIDUAL_LEAD)
        })
        .await;
        wait_for_card_update(
            &platform,
            "the residual's done card",
            CardUpdates::Latest,
            |card| card_header(card).contains("✅") && card_text(card).contains("收尾时补上的一段。"),
        )
        .await;
    })
    .await;

    assert_eq!(
        card_posts(&platform).await,
        posts_before + 1,
        "the residual opens exactly one neutral card: {:?}",
        platform.calls.lock().await
    );
    // The POST carries the neutral receipt — never the Wake's 承接 line.
    let posted = platform
        .replied_cards()
        .await
        .into_iter()
        .chain(platform.sent_cards().await)
        .find(|card| card_text(card).contains(RESIDUAL_LEAD))
        .expect("the neutral residual continuation was posted");
    assert!(
        !card_text(&posted).contains(WAKE_LEAD),
        "nothing resumed, so the card must not claim 「已恢复执行」: {posted}"
    );
    // The missed content is never dropped: it lands on that neutral card.
    let rendered = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        card_text(&rendered).contains("收尾时补上的一段。") && card_text(&rendered).contains(RESIDUAL_LEAD),
        "the missed content renders on the neutral card: {rendered}"
    );
    // The finalized ✅ card keeps its ending — the residual never rewrites it.
    assert!(
        !patches_to(&platform, "om_waiting")
            .await
            .iter()
            .any(|card| card_text(card).contains("收尾时补上的一段。")),
        "the finalized card is never rebuilt with the late tail: {:?}",
        platform.calls.lock().await
    );
    // The floor logs a warning when it fires.
    assert_line_level(&logs, "neutral residual card", "WARN");
}

/// Acceptance 2 of #606: the neutral residual floor fires AT MOST ONCE per
/// request, and the content is never dropped. Once the chain has posted its one
/// neutral card, a later late tail cannot post a second — it renders IN PLACE
/// on that same neutral card instead, keeping the ending the card already
/// carries (ADR-0074: a terminal Card's recorded ending is never rewritten, but
/// the content a user is owed is never dropped either). (The same-snapshot rule
/// #604 keeps this whole path near-unreachable, so the floor's overflow is rare
/// by construction.)
#[tokio::test]
async fn a_second_late_tail_does_not_post_a_second_neutral_card() {
    let _wd = test_work_dir();
    let done = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "第一条消息"),
        assistant(2_000, "第一轮回答。"),
    ])
    .with_executions(vec![execution(2_500)]);
    let (_dir, app, backend, platform) = scripted_app(vec![done], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), ctx("ses_test", "第一条消息"))
        .await
        .unwrap();
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Done)
    );
    name_request_card(&app).await;
    let posts_before = card_posts(&platform).await;

    script_transcript(
        &backend,
        vec![
            SessionTranscript::new(vec![
                user("msg_cola_anchor", 1_000, "第一条消息"),
                assistant(2_000, "第一轮回答。"),
                assistant(3_100, "收尾时补上的一段。"),
            ])
            .with_executions(vec![execution(2_500), execution(4_000)]),
        ],
    )
    .await;
    spawn_sync(&app);
    wait_for_card_update(
        &platform,
        "the neutral residual card's tail",
        CardUpdates::Any,
        |card| card_text(card).contains(RESIDUAL_LEAD) && card_text(card).contains("收尾时补上的一段。"),
    )
    .await;
    assert_eq!(
        card_posts(&platform).await,
        posts_before + 1,
        "the floor posts its one neutral card: {:?}",
        platform.calls.lock().await
    );

    // A later tail arrives after that neutral card settled: it must render IN
    // PLACE on the one neutral card — never a second card, never dropped.
    script_transcript(
        &backend,
        vec![
            SessionTranscript::new(vec![
                user("msg_cola_anchor", 1_000, "第一条消息"),
                assistant(2_000, "第一轮回答。"),
                assistant(3_100, "收尾时补上的一段。"),
                assistant(5_000, "又晚来的一段。"),
            ])
            .with_executions(vec![execution(2_500), execution(4_000), execution(6_000)]),
        ],
    )
    .await;
    wait_for_card_update(
        &platform,
        "the later tail lands on the one neutral card",
        CardUpdates::Latest,
        |card| card_text(card).contains(RESIDUAL_LEAD) && card_text(card).contains("又晚来的一段。"),
    )
    .await;

    assert_eq!(
        card_posts(&platform).await,
        posts_before + 1,
        "the residual floor posts exactly one neutral card per request: {:?}",
        platform.calls.lock().await
    );
    // The one neutral card carries BOTH late tails: the second is rendered in
    // place, never dropped and never moved onto a second card. It keeps the
    // ending it already recorded (ADR-0074) — no resumption header, no rewrite.
    let latest = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        card_text(&latest).contains(RESIDUAL_LEAD)
            && card_text(&latest).contains("收尾时补上的一段。")
            && card_text(&latest).contains("又晚来的一段。"),
        "the second late tail lands on the same neutral card: {latest}"
    );
    assert!(
        card_header(&latest).contains("✅"),
        "the neutral card keeps its recorded ending: {latest}"
    );
    assert!(
        !card_header(&latest).contains("恢复执行") && !card_header(&latest).contains("继续处理中"),
        "a late tail must not re-open the card as a resumption: {latest}"
    );
}

/// Finding 2 (spec #602 review, round 4): a later tail after the one neutral
/// residual card that OVERFLOWS one Card must not be built unsplit — where a
/// refused oversized PATCH would lose the remainder with nowhere to move it.
/// The residual in-place flush splits on the size overflow (the one allowed
/// mid-request continuation), so the overflow rides a continuation Card, and
/// the split stays neutral: no 「已恢复执行」 receipt, no Wake 承接 line.
#[tokio::test]
async fn an_overflowing_late_tail_on_the_residual_card_splits_instead_of_dropping() {
    let _wd = test_work_dir();
    let done = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "第一条消息"),
        assistant(2_000, "第一轮回答。"),
    ])
    .with_executions(vec![execution(2_500)]);
    let (_dir, app, backend, platform) = scripted_app(vec![done], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), ctx("ses_test", "第一条消息"))
        .await
        .unwrap();
    name_request_card(&app).await;
    let posts_before = card_posts(&platform).await;

    // The first late tail opens the one neutral residual card.
    script_transcript(
        &backend,
        vec![
            SessionTranscript::new(vec![
                user("msg_cola_anchor", 1_000, "第一条消息"),
                assistant(2_000, "第一轮回答。"),
                assistant(3_100, "收尾时补上的一段。"),
            ])
            .with_executions(vec![execution(2_500), execution(4_000)]),
        ],
    )
    .await;
    spawn_sync(&app);
    wait_for_card_update(&platform, "the neutral residual card", CardUpdates::Any, |card| {
        card_text(card).contains(RESIDUAL_LEAD) && card_text(card).contains("收尾时补上的一段。")
    })
    .await;
    assert_eq!(
        card_posts(&platform).await,
        posts_before + 1,
        "the floor posts its one neutral card: {:?}",
        platform.calls.lock().await
    );

    // A later tail overflows one Card: it must continue on a NEW card, never be
    // built unsplit on the residual card.
    let overflow = format!("{}【尾部标记】", "很长的回答。".repeat(1_200));
    script_transcript(
        &backend,
        vec![
            SessionTranscript::new(vec![
                user("msg_cola_anchor", 1_000, "第一条消息"),
                assistant(2_000, "第一轮回答。"),
                assistant(3_100, "收尾时补上的一段。"),
                assistant(5_000, &overflow),
            ])
            .with_executions(vec![execution(2_500), execution(4_000), execution(6_000)]),
        ],
    )
    .await;
    // The overflow's remainder must reach a card — the marker is the proof it
    // was not built unsplit and dropped.
    wait_for_any_card(&platform, "【尾部标记】").await;

    // The overflow's remainder rides a continuation card POST — the only place
    // a split's tail can go — instead of the unsplit residual card.
    let calls = platform.calls.lock().await.clone();
    let continuation = calls
        .iter()
        .find_map(|call| match call {
            PlatformCall::ReplyCard { card, .. } | PlatformCall::SendCard { card, .. }
                if card_text(card).contains("【尾部标记】") =>
            {
                Some(card)
            }
            _ => None,
        })
        .expect("an overflowing residual tail must split onto a continuation Card, never drop it");
    assert!(
        !card_text(continuation).contains(WAKE_LEAD),
        "the size split stays neutral, never a 「已恢复执行」 resumption: {continuation}"
    );
    assert!(
        !calls
            .iter()
            .filter_map(call_card)
            .any(|card| card_text(card).contains(WAKE_LEAD)),
        "a residual size split must never become a resumption Card: {calls:?}"
    );
}

/// Finding 2 (spec #602 review, round 5, #606): a top-level continuation — a
/// restart Fresh card, which has NO reply target and only a fallback chat — ends,
/// and then a Wake-less tail arrives. The residual split resolves a reply target
/// and bailed when it found none, so the tail was dropped. The content must land
/// IN PLACE on the existing card: never dropped, no 「已恢复执行」 receipt, and no
/// second residual card.
#[tokio::test]
async fn a_top_level_cards_wake_less_tail_lands_in_place() {
    let _wd = test_work_dir();
    let resumed = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "跑一下 CI"),
        assistant(2_000, "已经交给后台了。"),
        assistant(3_100, "CI 通过了。"),
    ])
    .with_executions(vec![execution(2_500), execution(4_000)])
    .with_wakes(vec![shell_wake(2_900)]);
    let (_dir, app, backend, platform) = scripted_app(vec![resumed], Some(SessionStatus::Idle)).await;
    assert!(
        !Turn::has_card(&app.cards_handle(), "ses_test").await,
        "the restart fixture has no card chain"
    );

    spawn_sync(&app);
    // The restart continuation is sent top-level (no reply target to recover)
    // and ends ✅ at the Wake's Execution boundary.
    wait_for_card_update(
        &platform,
        "the top-level continuation's done card",
        CardUpdates::Latest,
        |card| card_header(card).contains("✅") && card_text(card).contains("CI 通过了。"),
    )
    .await;
    assert_eq!(
        Turn::reply_target(&app.cards_handle(), "ses_test").await,
        None,
        "a top-level card has no reply target — the lobby case (#426)"
    );
    let posts_before = card_posts(&platform).await;

    // A Wake-less tail arrives after the run already reported idle: no new Wake
    // announced it, so this is the #606 residual floor.
    script_transcript(
        &backend,
        vec![
            SessionTranscript::new(vec![
                user("msg_cola_anchor", 1_000, "跑一下 CI"),
                assistant(2_000, "已经交给后台了。"),
                assistant(3_100, "CI 通过了。"),
                assistant(5_100, "收尾时补上的一段。"),
            ])
            .with_executions(vec![execution(2_500), execution(4_000), execution(6_000)])
            .with_wakes(vec![shell_wake(2_900)]),
        ],
    )
    .await;

    // The tail lands in place on the EXISTING top-level card.
    wait_for_card_update(&platform, "the late tail in place", CardUpdates::Latest, |card| {
        card_text(card).contains("收尾时补上的一段。")
    })
    .await;

    assert_eq!(
        card_posts(&platform).await,
        posts_before,
        "a Wake-less tail with no reply target must not post a second card: {:?}",
        platform.calls.lock().await
    );
    let last = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        card_text(&last).contains("收尾时补上的一段。"),
        "the tail is never dropped: {last}"
    );
    // The card was opened by a genuine restart Wake, so it already carries that
    // one 承接 line; the residual must add no SECOND resumption receipt — it
    // carries the neutral 「📄 还有更新」 label instead (#606).
    assert_eq!(
        card_text(&last).matches(WAKE_LEAD).count(),
        1,
        "the residual adds no second 「已恢复执行」 receipt: {last}"
    );
    assert!(
        card_text(&last).contains(RESIDUAL_LEAD),
        "the first in-place residual carries the neutral 「📄 还有更新」 label: {last}"
    );
}

/// Acceptance 5a: a Wake on a Session whose newest user message is EXTERNAL
/// stays unrendered — the external-message path is unchanged and the Wake
/// never moves the Sync Watermark (which accounts user messages only).
#[tokio::test]
async fn a_wake_when_the_newest_user_message_is_external_stays_unrendered() {
    let _wd = test_work_dir();
    // cola's own turn with a Wake that resumed it — and no external message
    // yet, so the Wake first renders (and must leave the watermark alone).
    let wake_only = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "跑一下 CI"),
        assistant(2_000, "已经交给后台了。"),
        assistant(3_100, "CI 通过了。"),
    ])
    .with_executions(vec![execution(2_500), execution(4_000)])
    .with_wakes(vec![shell_wake(2_900)]);
    let (_dir, app, backend, platform) = scripted_app(vec![wake_only], Some(SessionStatus::Idle)).await;
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_test".into(), 1_000);

    spawn_sync(&app);
    wait_for_any_card(&platform, WAKE_LEAD).await;
    // The Wake never moved the Sync Watermark: it still accounts user messages
    // only (the cola-authored message's own time).
    assert_eq!(
        app.external
            .last_user_msg_epoch
            .lock()
            .await
            .get("ses_test")
            .copied(),
        Some(1_000),
        "a Wake never moves the watermark"
    );

    // A NEWER external message then arrives: it notifies normally (the Wake
    // neither suppressed nor replayed anything), and — being the newest user
    // message — suppresses any further Wake rendering.
    script_transcript(
        &backend,
        vec![
            SessionTranscript::new(vec![
                user("msg_cola_anchor", 1_000, "跑一下 CI"),
                assistant(2_000, "已经交给后台了。"),
                assistant(3_100, "CI 通过了。"),
                user("msg_ext_user", 5_000, "OpenChamber 的消息"),
            ])
            .with_executions(vec![execution(2_500), execution(4_000)])
            .with_wakes(vec![shell_wake(2_900)]),
        ],
    )
    .await;
    wait_for_any_card(&platform, "OpenChamber 的消息").await;

    let posted = continuation_sends(&platform).await.len();
    assert!(posted >= 1, "the wake-only pass rendered its continuation");
    // Many more passes with the external message newest: no NEW continuation
    // is posted (the render may PATCH the one card in place as often as it
    // likes — a send is what a re-post would add).
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        continuation_sends(&platform).await.len(),
        posted,
        "a Wake must not render when the newest user message is external: {:?}",
        platform.calls.lock().await
    );
}

/// Acceptance 5b: a Wake on a non-active Session is not rendered while it is
/// away — ADR-0017's no-interleaving scope is unchanged. The missed Wake
/// renders when the Session becomes active again (collect.rs).
#[tokio::test]
async fn a_wake_on_a_non_active_session_is_not_rendered() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    // The Wake lives on the historical session; the active session has no user
    // message at all.
    mock.given_transcript(
        "ses_hist",
        vec![
            SessionTranscript::new(vec![
                user("msg_cola_anchor", 1_000, "跑一下 CI"),
                assistant(2_000, "已经交给后台了。"),
                assistant(3_100, "CI 通过了。"),
            ])
            .with_executions(vec![execution(2_500), execution(4_000)])
            .with_wakes(vec![shell_wake(2_900)]),
        ],
    );
    let (app, platform) = build_app(cfg, mock).await;
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    // set_active pushes to the front, so the LAST seeded entry is the active
    // one.
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: key.clone(),
            session_id: "ses_hist".into(),
            directory: "/tmp/hist".into(),
            agent: None,
            model: None,
            auto_accept: false,
            topic_anchor: None,
            topic_root: None,
            variant: None,

            origin: crate::config::ThreadOrigin::Unknown,
        },
    )
    .await;
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: key.clone(),
            session_id: "ses_active".into(),
            directory: "/tmp/active".into(),
            agent: None,
            model: None,
            auto_accept: false,
            topic_anchor: None,
            topic_root: None,
            variant: None,

            origin: crate::config::ThreadOrigin::Unknown,
        },
    )
    .await;

    spawn_sync(&app);
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert!(
        continuation_sends(&platform).await.is_empty(),
        "a Wake on a non-active session must stay unrendered: {:?}",
        platform.calls.lock().await
    );
    assert_eq!(
        CardOwnership::read(&app.cards_handle(), &app.waits_handle(), "ses_hist")
            .await
            .chain_id(),
        None,
        "no card chain may be armed for the historical session"
    );
}

/// A Wake never double-renders into a card a live Turn/renderer owns.
#[tokio::test]
async fn a_live_card_is_never_split_by_a_wake() {
    let _wd = test_work_dir();
    let resumed = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "跑一下 CI"),
        assistant(2_000, "已经交给后台了。"),
        assistant(3_100, "CI 通过了。"),
    ])
    .with_executions(vec![execution(2_500), execution(4_000)])
    .with_wakes(vec![shell_wake(2_900)]);
    let (_dir, app, _backend, platform) = scripted_app(vec![resumed], Some(SessionStatus::Idle)).await;
    // A live card owns the session (as a running Turn or renderer would).
    Turn::seed_card(&app.cards_handle(), "ses_test", Some("om_live")).await;
    Turn::set_card_state(&app.cards_handle(), "ses_test", CardState::Streaming).await;
    Turn::set_reply_target(&app.cards_handle(), "ses_test", "msg_1").await;
    let chain = CardOwnership::read(&app.cards_handle(), &app.waits_handle(), "ses_test")
        .await
        .chain_id();

    spawn_sync(&app);
    tokio::time::sleep(Duration::from_millis(150)).await;

    assert!(
        continuation_sends(&platform).await.is_empty(),
        "a live card must not be split by a Wake: {:?}",
        platform.calls.lock().await
    );
    assert_eq!(
        CardOwnership::read(&app.cards_handle(), &app.waits_handle(), "ses_test")
            .await
            .chain_id(),
        chain,
        "the live chain must be left untouched"
    );
}

/// The Wake step is card-independent: it holds no accumulator across passes, so
/// a second Session Sync pass over the same read is a no-op — one Wake, one
/// continuation card, no replay on every poll.
#[tokio::test]
async fn a_rendered_wake_is_never_re_posted() {
    let _wd = test_work_dir();
    let resumed = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "跑一下 CI"),
        assistant(2_000, "已经交给后台了。"),
        assistant(3_100, "CI 通过了。"),
    ])
    .with_executions(vec![execution(2_500), execution(4_000)])
    .with_wakes(vec![shell_wake(2_900)]);
    let (_dir, app, _backend, platform) = scripted_app(vec![resumed], Some(SessionStatus::Idle)).await;

    spawn_sync(&app);
    // The ✅ can only be this continuation's (a fresh app, one card), and the
    // resumed text ties the wait to it.
    wait_for_card_update(
        &platform,
        "the continuation's done card",
        CardUpdates::Latest,
        |card| card_header(card).contains("✅") && card_text(card).contains("CI 通过了。"),
    )
    .await;
    let posted = continuation_sends(&platform).await.len();
    assert!(posted >= 1, "the Wake must post its continuation first");

    // Many more sync passes over the same read: the card chain already holds
    // the Wake's work, so nothing new is owed. Only SENDS count: the render
    // PATCHes the one card as it streams.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        continuation_sends(&platform).await.len(),
        posted,
        "a rendered Wake must not be re-posted on every poll: {:?}",
        platform.calls.lock().await
    );
}

/// A second completion resumes the SAME card again — no chain of continuation
/// cards (ADR-0066 acceptance 3). The resumed run leaves a new Background Task
/// live, so the card yields back to 「⏳ 等待后台任务」 with its remaining list;
/// the second task's Wake then resumes that same card in place: its own entry,
/// its own work, and the final ✅ all land there. Nothing is ever posted.
#[tokio::test]
async fn a_second_wake_resumes_the_same_card_again() {
    let _wd = test_work_dir();
    let waiting = yielding_shell_transcript();
    let (_dir, app, backend, platform) = scripted_app(vec![waiting], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), ctx("ses_test", "跑一下 CI"))
        .await
        .unwrap();
    name_request_card(&app).await;
    let posts_before = card_posts(&platform).await;

    // The first completion resumes the card, and its run backgrounds a SECOND
    // task: the card yields back to 「⏳ 等待后台任务」 with the remaining list.
    let first_resumed = woken_shell_transcript(
        vec![
            assistant(3_100, "CI 通过了。"),
            background_shell_launch(3_200, "call_bg2", "sh_bg2", "再次运行"),
        ],
        &[2_500, 4_000],
    )
    .with_background_tasks(vec![another_background_shell(3_200)]);
    script_transcript(&backend, vec![first_resumed]).await;
    spawn_sync(&app);
    wait_for_card_update(
        &platform,
        "the card waiting on the second task",
        CardUpdates::Latest,
        |card| card_text(card).contains("CI 通过了。") && card_text(card).contains("· shell：**再次运行**"),
    )
    .await;
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Waiting),
        "a live task yields the resumed card back to ⏳"
    );

    // The second task's completion: its own Wake, its own work, a new boundary.
    let mut second_wake = shell_wake(4_900);
    second_wake.shell_id = Some("sh_bg2".into());
    second_wake.job_id = Some("sh_bg2".into());
    second_wake.label = Some("再次运行".into());
    script_transcript(
        &backend,
        vec![
            SessionTranscript::new(vec![
                user("msg_cola_anchor", 1_000, "跑一下 CI"),
                assistant(2_000, "已经交给后台了。"),
                assistant(3_100, "CI 通过了。"),
                background_shell_launch(3_200, "call_bg2", "sh_bg2", "再次运行"),
                assistant(5_100, "合并完成。"),
            ])
            .with_executions(vec![execution(2_500), execution(4_000), execution(6_000)])
            .with_wakes(vec![shell_wake(2_900), second_wake]),
        ],
    )
    .await;
    wait_for_card_update(
        &platform,
        "the resumed card's second ending",
        CardUpdates::Latest,
        |card| card_header(card).contains("✅") && card_text(card).contains("合并完成。"),
    )
    .await;

    // Both runs live on the ONE request card: both entries, both runs' work.
    let last = platform.updated_cards().await.last().cloned().unwrap();
    let text = card_text(&last);
    assert!(
        text.contains("CI 通过了。") && text.contains("合并完成。"),
        "the same card carries both resumed runs: {last}"
    );
    assert_eq!(
        text.matches("shell 完成").count(),
        2,
        "each completion leaves its own entry, once: {last}"
    );
    assert!(
        !text.contains("⏳ 后台任务（"),
        "the second retirement leaves no live list: {last}"
    );
    assert!(
        !text.contains(WAKE_LEAD),
        "no continuation was ever posted for either Wake: {last}"
    );
    assert_eq!(
        card_posts(&platform).await,
        posts_before,
        "two completions, still one card: {:?}",
        platform.calls.lock().await
    );
    // Both completions' PATCHes went to the request's own card.
    assert!(
        patches_to(&platform, "om_waiting").await.len() >= 2,
        "the request's card is the one that flowed: {:?}",
        platform.calls.lock().await
    );
}

/// A `/stop` over a still-waiting card is not the ending of the Wake that
/// follows: nothing was running to interrupt, so the command only records the
/// marker and acks both possible endings (#492), and the marker is cleared when
/// the continuation arms — the same rule a fresh Turn applies (ADR-0043). So
/// "a later Wake continues on a new card" holds after a stop. A stop landing
/// after the arm still finalizes ⏹ (the test above).
#[tokio::test]
async fn a_wake_clears_a_stale_stop_marker() {
    let _wd = test_work_dir();
    let waiting = yielding_shell_transcript();
    let (_dir, app, backend, platform) = scripted_app(vec![waiting], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), ctx("ses_test", "跑一下 CI"))
        .await
        .unwrap();
    // The operator stops the still-waiting card: the interrupt is a no-op
    // upstream, so the ack names the quiet true end AND the resuming Wake it
    // may instead reach, and the card stays waiting.
    send_command(&app, "/stop", "msg_stop").await;
    assert!(
        app.stopped_sessions.lock().await.contains("ses_test"),
        "the stop records its marker"
    );
    let texts = platform.texts().await.join("\n");
    assert!(
        texts.contains(STOPPED_WAITING),
        "the waiting card is acked: {texts}"
    );
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Waiting),
        "the command does not restamp the waiting card — the quiet end or its Wake does"
    );

    script_transcript(
        &backend,
        vec![woken_shell_transcript(
            vec![assistant(3_100, "CI 通过了。")],
            &[2_500, 4_000],
        )],
    )
    .await;

    spawn_sync(&app);
    // The waiting card is not ✅ on its own; the resumed text ties the wait to
    // the continuation that answers the stale-marker rule under test.
    wait_for_card_update(
        &platform,
        "the continuation's done card",
        CardUpdates::Latest,
        |card| card_header(card).contains("✅") && card_text(card).contains("CI 通过了。"),
    )
    .await;

    assert!(
        !app.stopped_sessions.lock().await.contains("ses_test"),
        "the Wake that started new work clears the stale marker"
    );
    let last = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        !card_header(&last).contains("已停止"),
        "a stop from before the Wake must not abort the resumed run: {last}"
    );
    assert!(card_text(&last).contains("CI 通过了。"), "{last}");
}

/// The panel-grace rule the shared loop adopted from the follow (#386, ADR-0120):
/// a Wake continuation whose settle says `Waiting` (a live Background Task) but
/// whose card still carries a live `⏳` panel must not settle immediately — the
/// panel gets the grace. When it never settles, the loop ends by its own
/// Waiting decision; the panel is not an ending of its own, and a waiting card
/// (its step is not over) keeps the ordinary live render.
#[tokio::test]
async fn a_live_panel_takes_the_grace_before_the_wake_yields() {
    let _wd = test_work_dir();
    let waiting = yielding_shell_transcript();
    let (_dir, app, backend, platform) = scripted_app(vec![waiting], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), ctx("ses_test", "跑一下 CI"))
        .await
        .unwrap();

    // The resumed run starts a foreground tool that never settles, retires the
    // first task and backgrounds a second one: the settle says Waiting, the
    // card's panel says live.
    script_transcript(
        &backend,
        vec![
            woken_shell_transcript(vec![assistant_with_live_tool(3_100)], &[2_500, 4_000])
                .with_background_tasks(vec![another_background_shell(3_200)]),
        ],
    )
    .await;
    app.external.wake_settle_grace_ms.store(300, Ordering::Relaxed);

    spawn_sync(&app);
    wait_for_card_text(&platform, "⏳ bash").await;
    // The grace gates the yield: the live panel is not surrendered early.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let live = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        !card_header(&live).contains("等待后台任务"),
        "the live panel takes its grace before the yield: {live}"
    );

    wait_for_card_header(&platform, "等待后台任务").await;
    let last = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        !card_header(&last).contains("出错") && !card_text(&last).contains("**错误**"),
        "the card ends by its own Waiting decision, not a panel failure: {last}"
    );
    assert!(
        card_text(&last).contains("⏳ bash"),
        "a waiting card keeps its live panel (its step is not over): {last}"
    );
}

/// #457: the renderer's idle bound and the Wake settle grace are independent
/// knobs. A tiny idle bound must not shorten the grace — the live panel still
/// gets its full window before the loop yields (setting either knob always
/// moves its own timing, never the other's).
#[tokio::test]
async fn a_tiny_idle_bound_does_not_shorten_the_wake_settle_grace() {
    let _wd = test_work_dir();
    let waiting = yielding_shell_transcript();
    let (_dir, app, backend, platform) = scripted_app(vec![waiting], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), ctx("ses_test", "跑一下 CI"))
        .await
        .unwrap();

    // The resumed run leaves a live `⏳` panel the settle must grace.
    script_transcript(
        &backend,
        vec![
            woken_shell_transcript(vec![assistant_with_live_tool(3_100)], &[2_500, 4_000])
                .with_background_tasks(vec![another_background_shell(3_200)]),
        ],
    )
    .await;
    // The two knobs are separate: the idle bound is 1 ms (it must not matter
    // here), the settle grace is the long one. `spawn_sync` injects the loop
    // cadences (20 ms sync / 5 ms settle), so the grace's own timing is
    // observable.
    app.external.render_idle_timeout_ms.store(1, Ordering::Relaxed);
    app.external.wake_settle_grace_ms.store(300, Ordering::Relaxed);
    spawn_sync(&app);

    // The resume lands, then the panel waits out its grace: well before 300 ms
    // a tiny idle bound must not have ended anything.
    wait_for_card_update(&platform, "the resuming card", CardUpdates::Latest, |card| {
        card_header(card).contains("继续处理")
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let live = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        !card_header(&live).contains("等待后台任务"),
        "a 1 ms renderer idle bound must not shorten the 300 ms settle grace: {live}"
    );
    // The grace itself still gates the yield.
    wait_for_card_header(&platform, "等待后台任务").await;
    let last = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        card_text(&last).contains("⏳ bash"),
        "past the grace the loop yields by its own decision: {last}"
    );
}

/// AC7 on the out-of-turn loop (ADR-0120, #1240): a Wake continuation whose
/// settle says `Done` while the card still carries a live `⏳` panel takes the
/// grace, then ends ✅ with the panel degraded to 「⚠️ 状态未知」 — one fact
/// (the Turn ended) and another (the call's fate is unknown), never a `✅`
/// beside a `⏳` and never a `**错误**` line.
#[tokio::test]
async fn a_wake_continuation_settles_done_over_an_unknown_panel() {
    let _wd = test_work_dir();
    let waiting = yielding_shell_transcript();
    let (_dir, app, backend, platform) = scripted_app(vec![waiting], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), ctx("ses_test", "跑一下 CI"))
        .await
        .unwrap();

    // The resumed run's only content is a `bash` call that never settles: no
    // live run and no background task, so the settle decision is the true end.
    script_transcript(
        &backend,
        vec![woken_shell_transcript(
            vec![assistant_with_live_tool(3_100)],
            &[2_500, 4_000],
        )],
    )
    .await;
    app.external.wake_settle_grace_ms.store(300, Ordering::Relaxed);
    spawn_sync(&app);

    wait_for_card_text(&platform, "⏳ bash").await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let live = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        !card_header(&live).contains("完成") && !card_text(&live).contains("⚠️ 状态未知"),
        "the panel is not degraded before the grace: {live}"
    );

    // One rendered card carries both facts: the ✅ header and the ⚠️ panel.
    let settled = wait_for("a Done card with an unknown-state panel", || async {
        platform
            .updated_cards()
            .await
            .into_iter()
            .find(|card| card_header(card) == "✅ 完成" && card_text(card).contains("⚠️ 状态未知"))
    })
    .await;
    assert!(
        card_text(&settled).contains("运行已结束，无法确认此调用是否完成"),
        "the live panel reports its unknown state on the ended card: {settled}"
    );
    assert!(
        !card_text(&settled).contains("⏳ bash"),
        "no running panel may remain on the Done card: {settled}"
    );
    assert!(
        !card_text(&settled).contains("**错误**"),
        "a call's unknown fate is no Turn failure: {settled}"
    );
}

/// #1240 review, blocking 2: the panel grace must bound an UNDECIDED settle on
/// the out-of-turn loop too. A crashed run whose newest Wake Execution never
/// bounded keeps the settle read `Running`; both reads answer, so the
/// lost-contact grace never fires, and the loop cannot poll forever. Past the
/// grace the loop ends by the true end: ✅ with the live panel degraded to
/// 「⚠️ 状态未知」.
#[tokio::test]
async fn an_undecided_settle_ends_the_wake_loop_at_the_panel_grace() {
    let _wd = test_work_dir();
    let waiting = yielding_shell_transcript();
    let (_dir, app, backend, platform) = scripted_app(vec![waiting], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), ctx("ses_test", "跑一下 CI"))
        .await
        .unwrap();

    // The resumed read carries a live tool, and its only Execution boundary
    // (2_500) PRECEDES the Wake at 2_900: `wakes_answered` stays false, so the
    // settle decision never decides.
    script_transcript(
        &backend,
        vec![woken_shell_transcript(
            vec![assistant_with_live_tool(3_100)],
            &[2_500],
        )],
    )
    .await;
    app.external.wake_settle_grace_ms.store(300, Ordering::Relaxed);
    spawn_sync(&app);

    wait_for_card_text(&platform, "⏳ bash").await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let live = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        !card_header(&live).contains("完成") && card_text(&live).contains("⏳ bash"),
        "the grace keeps the card live first: {live}"
    );

    // Past the grace the loop terminates instead of observing forever.
    let settled = wait_for("a Done card with an unknown-state panel", || async {
        platform
            .updated_cards()
            .await
            .into_iter()
            .find(|card| card_header(card) == "✅ 完成" && card_text(card).contains("⚠️ 状态未知"))
    })
    .await;
    assert!(
        card_text(&settled).contains("运行已结束，无法确认此调用是否完成"),
        "the live panel reports its unknown state on the ended card: {settled}"
    );
    assert!(
        !card_text(&settled).contains("⏳ bash") && !card_text(&settled).contains("**错误**"),
        "no running panel and no invented failure: {settled}"
    );
}

/// The status-read rule the shared loop adopted from the follow: a Wake
/// continuation whose status read fails never claims an ending from the
/// transcript — it reads settleable here — and the lost-contact grace owns the
/// state instead. The old Wake loop settled from the last known transcript.
#[tokio::test]
async fn an_unreadable_status_never_settles_a_wake_before_the_grace() {
    let _wd = test_work_dir();
    let waiting = yielding_shell_transcript();
    let (_dir, app, backend, platform) = scripted_app(vec![waiting], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), ctx("ses_test", "跑一下 CI"))
        .await
        .unwrap();

    // The resumed run reads settleable (its boundary landed, nothing live) ...
    script_transcript(
        &backend,
        vec![woken_shell_transcript(
            vec![assistant(3_100, "CI 通过了。")],
            &[2_500, 4_000],
        )],
    )
    .await;
    // ... but the status read never answers, so no ending may be claimed.
    backend.session_status_fails.store(true, Ordering::SeqCst);
    app.external.wake_settle_grace_ms.store(400, Ordering::Relaxed);

    spawn_sync(&app);
    // The resumed work still streams (the transcript is readable) ...
    wait_for_card_text(&platform, "CI 通过了。").await;
    // ... and nothing settles before the grace: the card stays live.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let live = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        !card_header(&live).contains("✅"),
        "no ending may be claimed from a broken status read: {live}"
    );
    assert!(!card_header(&live).contains("已失去联系"), "{live}");

    // The grace then ends it Lost contact — cola's own blindness, not a Turn
    // failure (#1242) — never Done from the transcript.
    wait_for_card_header(&platform, "已失去联系").await;
    let last = platform.updated_cards().await.last().cloned().unwrap();
    assert_eq!(card_header(&last), "📡 已失去联系");
}

/// ADR-0059's routing key, waiting-window half: the waiting yield left the
/// Session idle and handed the guard back, so a message arriving now starts a
/// NEW Turn on a new card — never a Supplement merged into the ended chain.
/// The held prompt keeps the new Turn observable at its card.
#[tokio::test]
async fn a_message_in_the_waiting_window_starts_a_new_turn() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let waiting = yielding_shell_transcript();
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_transcript("ses_test", vec![waiting]);
    backend.with_session_status("ses_test", Some(SessionStatus::Idle));
    // Hold every prompt: the single permit lets the first Turn reach its
    // waiting yield, and the second message's held prompt keeps the new
    // Turn's in-flight card observable.
    let gate = backend.hold_prompts();
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    app.turn_render_poll_ms.store(5, Ordering::Relaxed);
    // The first Turn: idle + a live Background Task yields 「等待后台任务」 and
    // hands the guard back.
    let first = spawn_turn(&app, ctx("ses_test", "跑一下 CI"));
    gate.add_permits(1);
    let result = tokio::time::timeout(Duration::from_secs(5), first)
        .await
        .expect("the first turn must reach the waiting yield")
        .unwrap();
    result.unwrap();
    wait_for_card_header(&platform, "等待后台任务").await;
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Waiting)
    );
    assert!(
        !app.inflight.lock().await.contains("ses_test"),
        "the waiting yield must release the guard"
    );
    let waiting_anchor = Turn::armed_turn_anchor(&app.cards_handle(), "ses_test").await;
    assert!(waiting_anchor.is_some(), "the waiting card keeps its accumulator");

    // The next message arrives in the waiting window: idle, so a new Turn.
    // Hold its prompt: the first prompt's permit was returned when it
    // completed, so take it here — the new Turn's submit stays in flight
    // (holding the guard) while the assertions below observe it.
    let _held = Arc::clone(&gate)
        .acquire_owned()
        .await
        .expect("the prompt gate is open");
    let second = {
        let app = Arc::clone(&app);
        tokio::spawn(async move {
            app.handle_message(incoming(
                "msg_next".into(),
                "chat_1".into(),
                "p2p".into(),
                None,
                "新问题".into(),
                None,
            ))
            .await;
        })
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        wait_for("the new Turn replies its own card to the message", || async {
            let replied = {
                let calls = platform.calls.lock().await;
                calls
                    .iter()
                    .any(|c| matches!(c, PlatformCall::ReplyCard { reply_to, .. } if reply_to == "msg_next"))
            };
            if replied { Some(()) } else { None }
        })
        .await
    })
    .await
    .expect("the new Turn replies its own card to the message");

    // The submit is recorded before the prompt gate, so wait for it instead of
    // racing the Turn's work-context read that sits between the card and the
    // prompt (the held permit keeps the Turn in flight from here on).
    tokio::time::timeout(Duration::from_secs(5), async {
        wait_for("the new Turn's submit is recorded", || async {
            if backend.prompt_calls.lock().await.iter().any(|t| t == "新问题") {
                Some(())
            } else {
                None
            }
        })
        .await
    })
    .await
    .expect("the new Turn's submit is recorded");
    assert!(
        app.inflight.lock().await.contains("ses_test"),
        "the new Turn holds the guard while its prompt is in flight"
    );
    assert_ne!(
        Turn::armed_turn_anchor(&app.cards_handle(), "ses_test").await,
        waiting_anchor,
        "the new Turn replaces the waiting accumulator (a new card)"
    );
    assert!(
        !platform.texts().await.iter().any(|t| t.contains("还在处理中")),
        "the waiting session is not answered busy: {:?}",
        platform.calls.lock().await
    );
    assert!(
        platform
            .calls
            .lock()
            .await
            .iter()
            .filter_map(call_card)
            .all(|card| !card_text(card).contains("📨 已收到补充")),
        "an idle waiting session takes a normal Turn, never a Supplement split: {:?}",
        platform.calls.lock().await
    );

    // Release the held prompt so the new Turn can finish.
    gate.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), second)
        .await
        .expect("the new Turn must finish")
        .unwrap();
    assert!(!app.inflight.lock().await.contains("ses_test"));
}

/// Fix 1 (live defect): the Fresh path must not resurrect a Wake the
/// conversation has moved past. A user message NEWER than the newest Wake
/// proves a later cola life already saw or superseded it, and re-posting would
/// replay every turn after the Wake; with no newer user message the genuine
/// restart case still posts.
#[tokio::test]
async fn a_stale_wake_is_not_reposted_after_a_restart() {
    let _wd = test_work_dir();
    // The Wake resumed a run, and a LATER cola turn followed it: the
    // conversation has moved past the Wake.
    let stale = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "跑一下 CI"),
        assistant(2_000, "已经交给后台了。"),
        assistant(3_100, "CI 通过了。"),
        user("msg_cola_later", 5_000, "后来我又说了一句"),
        assistant(5_100, "好的。"),
    ])
    .with_executions(vec![execution(2_500), execution(4_000), execution(6_000)])
    .with_wakes(vec![shell_wake(2_900)]);
    let (_dir, app, backend, platform) = scripted_app(vec![stale], Some(SessionStatus::Idle)).await;

    spawn_sync(&app);
    // Several sync passes over the stale read: no Fresh card may be posted.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        continuation_sends(&platform).await.is_empty(),
        "a Wake the conversation moved past must not be re-posted: {:?}",
        platform.calls.lock().await
    );

    // The same restart read WITHOUT the later user message is the genuine
    // case: the Wake's run is still pending (or it finished while cola was
    // down), so the continuation must post.
    script_transcript(
        &backend,
        vec![woken_shell_transcript(
            vec![assistant(3_100, "CI 通过了。")],
            &[2_500, 4_000],
        )],
    )
    .await;
    wait_for_any_card(&platform, WAKE_LEAD).await;
    assert!(
        platform.sent_cards().await.iter().any(is_continuation),
        "the genuine restart Wake still posts: {:?}",
        platform.calls.lock().await
    );
}

/// The Fresh read a restart continuation is judged on: the yielded CI turn
/// whose `wake` resumed it, the resumed work already arrived, and the Execution
/// boundaries that leave it ended — so the read renders.
fn fresh_resume_after(wake: Wake) -> SessionTranscript {
    SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "跑一下 CI"),
        assistant(2_000, "已经交给后台了。"),
        assistant(3_100, "CI 通过了。"),
    ])
    .with_executions(vec![execution(2_500), execution(4_000)])
    .with_wakes(vec![wake])
}

/// Spec #602: only a GENUINE resumption may open a continuation Card. On the
/// Fresh path (a restart with no chain in this process) a Wake whose source
/// this build cannot classify — `Other(_)` or `Unknown` — is not a resumption,
/// so even with renderable work it must read as no Wake and open no Card. The
/// live-card path already gates on the source (#605); this locks the Fresh path
/// to the same rule. The genuine `Restart` source still posts on the same read.
#[tokio::test]
async fn an_other_wake_opens_no_fresh_continuation() {
    a_non_genuine_wake_opens_no_fresh_continuation(WakeSource::Other("mystery".into())).await;
}

/// The `Unknown` sibling of [`an_other_wake_opens_no_fresh_continuation`].
#[tokio::test]
async fn an_unknown_wake_opens_no_fresh_continuation() {
    a_non_genuine_wake_opens_no_fresh_continuation(WakeSource::Unknown).await;
}

async fn a_non_genuine_wake_opens_no_fresh_continuation(source: WakeSource) {
    let _wd = test_work_dir();
    let mut mislabelled = shell_wake(2_900);
    mislabelled.source = source;
    let (_dir, app, backend, platform) =
        scripted_app(vec![fresh_resume_after(mislabelled)], Some(SessionStatus::Idle)).await;
    assert!(
        !Turn::has_card(&app.cards_handle(), "ses_test").await,
        "the restart fixture has no card chain"
    );

    spawn_sync(&app);
    // Several sync passes over the read: no Fresh card may be posted.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        continuation_sends(&platform).await.is_empty(),
        "a non-genuine Wake must not open a Fresh continuation: {:?}",
        platform.calls.lock().await
    );

    // The same restart read with a GENUINE source still posts: the filter drops
    // only the non-resumption, never the resumption itself.
    let mut restart = shell_wake(2_900);
    restart.source = WakeSource::Restart;
    restart.label = None;
    script_transcript(&backend, vec![fresh_resume_after(restart)]).await;
    wait_for_any_card(&platform, WAKE_LEAD).await;
    assert!(
        platform.sent_cards().await.iter().any(is_continuation),
        "a genuine restart Wake still posts: {:?}",
        platform.calls.lock().await
    );
}

/// Acceptance 1 (ADR-0061): a Wake a previous cola life already announced is
/// never re-posted after a restart — the durable Wake Watermark is the fact
/// the lost card left behind, and without it the Fresh path re-announces
/// (#424).
#[tokio::test]
async fn an_announced_wake_is_not_reposted_after_a_restart() {
    let _wd = test_work_dir();
    let resumed = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "跑一下 CI"),
        assistant(2_000, "已经交给后台了。"),
        assistant(3_100, "CI 通过了。"),
    ])
    .with_executions(vec![execution(2_500), execution(4_000)])
    .with_wakes(vec![shell_wake(2_900)]);
    let (_dir, app, _backend, platform) = scripted_app(vec![resumed], Some(SessionStatus::Idle)).await;
    // The previous life's card announced this Wake before the restart.
    app.cards_handle()
        .chains
        .advance("ses_test", "msg_wake_2900", 2_900);

    spawn_sync(&app);
    // Several sync passes over the read: no Fresh card may be posted.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        continuation_sends(&platform).await.is_empty(),
        "an announced Wake must not be re-posted after a restart: {:?}",
        platform.calls.lock().await
    );
}

/// Acceptance 2 (ADR-0061): a Wake NEWER than the watermark still continues —
/// the mark covers only what a previous life has shown, so work that finished
/// while cola was down is never lost.
#[tokio::test]
async fn a_wake_newer_than_the_watermark_still_continues() {
    let _wd = test_work_dir();
    let resumed = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "跑一下 CI"),
        assistant(2_000, "已经交给后台了。"),
        assistant(3_100, "CI 通过了。"),
    ])
    .with_executions(vec![execution(2_500), execution(4_000)])
    .with_wakes(vec![shell_wake(2_900)]);
    let (_dir, app, _backend, platform) = scripted_app(vec![resumed], Some(SessionStatus::Idle)).await;
    // An older Wake was announced before the restart; this one was not.
    app.cards_handle()
        .chains
        .advance("ses_test", "msg_wake_1900", 1_900);

    spawn_sync(&app);
    wait_for_any_card(&platform, WAKE_LEAD).await;
    assert!(
        platform.sent_cards().await.iter().any(is_continuation),
        "a Wake newer than the watermark must still continue: {:?}",
        platform.calls.lock().await
    );
}

/// #424 follow-up (live 2026-09-30): once the restart continuation has
/// rendered the Wake's work and finalized, later Sync passes must post
/// nothing. The chain probe judged the whole newest-user Turn against the
/// Fresh card's state — whose scope starts at the Wake — so the pre-Wake
/// content the lost card had shown read as unrendered on every pass and a
/// fresh 承接 card looped out each Sync tick.
#[tokio::test]
async fn a_settled_restart_continuation_is_not_re_split() {
    let _wd = test_work_dir();
    let resumed = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "跑一下 CI"),
        assistant(2_000, "已经交给后台了。"),
        assistant(3_100, "CI 通过了。"),
    ])
    .with_executions(vec![execution(2_500), execution(4_000)])
    .with_wakes(vec![shell_wake(2_900)]);
    let (_dir, app, _backend, platform) = scripted_app(vec![resumed], Some(SessionStatus::Idle)).await;
    // A topic session whose anchor a continuation can reply to: a lobby has
    // no reply target, so the loop's re-split aborts with a warning instead
    // of posting the cards the live defect showed.
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "om_wake_topic".into()),
            session_id: "ses_test".into(),
            directory: "/work".into(),
            agent: None,
            model: None,
            variant: None,
            auto_accept: false,
            topic_anchor: Some("om_anchor".into()),
            topic_root: None,

            origin: crate::config::ThreadOrigin::Unknown,
        },
    )
    .await;

    spawn_sync(&app);
    // The restart continuation posts once and settles ✅.
    wait_for_card_update(
        &platform,
        "the restart continuation's done card",
        CardUpdates::Latest,
        |card| card_header(card).contains("✅") && card_text(card).contains("CI 通过了。"),
    )
    .await;
    let posted = continuation_sends(&platform).await.len();

    // Several more sync passes over the same read: no further card may post.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        continuation_sends(&platform).await.len(),
        posted,
        "a settled restart continuation must not be re-split: {:?}",
        platform.calls.lock().await
    );
}

/// Acceptance 3 (ADR-0061): a message being admitted blocks the Fresh post —
/// the claim is set before the Turn writes the prompt, so the Sync's stale
/// read cannot race it — and releasing the claim lets the continuation post.
#[tokio::test]
async fn an_inbound_claim_blocks_then_releases_the_fresh_post() {
    let _wd = test_work_dir();
    let resumed = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "跑一下 CI"),
        assistant(2_000, "已经交给后台了。"),
        assistant(3_100, "CI 通过了。"),
    ])
    .with_executions(vec![execution(2_500), execution(4_000)])
    .with_wakes(vec![shell_wake(2_900)]);
    let (_dir, app, _backend, platform) = scripted_app(vec![resumed], Some(SessionStatus::Idle)).await;
    app.waits_handle().note_inbound("ses_test").await;

    spawn_sync(&app);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        continuation_sends(&platform).await.is_empty(),
        "an inbound claim must block the Fresh post: {:?}",
        platform.calls.lock().await
    );

    app.waits_handle().clear_inbound("ses_test").await;
    wait_for_any_card(&platform, WAKE_LEAD).await;
    assert!(
        platform.sent_cards().await.iter().any(is_continuation),
        "the claim's release lets the continuation post: {:?}",
        platform.calls.lock().await
    );
}

/// Acceptance 3 (ADR-0061), the corroborating read: a message that IS in the
/// store — another shared-store client's — is invisible to the Sync's stale
/// read; the pre-send re-read sees the newest user anchor moved and bails.
#[tokio::test]
async fn a_changed_anchor_in_the_recheck_blocks_the_fresh_post() {
    let _wd = test_work_dir();
    let wake_read = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "跑一下 CI"),
        assistant(2_000, "已经交给后台了。"),
        assistant(3_100, "CI 通过了。"),
    ])
    .with_executions(vec![execution(2_500), execution(4_000)])
    .with_wakes(vec![shell_wake(2_900)]);
    let moved_on = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "跑一下 CI"),
        assistant(2_000, "已经交给后台了。"),
        assistant(3_100, "CI 通过了。"),
        user("msg_ext", 5_000, "等一下，先别继续"),
        assistant(5_100, "好。"),
    ])
    .with_executions(vec![execution(2_500), execution(4_000), execution(6_000)])
    .with_wakes(vec![shell_wake(2_900)]);
    let (_dir, app, _backend, platform) =
        scripted_app(vec![wake_read, moved_on], Some(SessionStatus::Idle)).await;

    spawn_sync(&app);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        continuation_sends(&platform).await.is_empty(),
        "a moved-on conversation must not get a Fresh continuation: {:?}",
        platform.calls.lock().await
    );
}

/// Fix 2 (live defect): a Fresh card is sent top-level (a restart leaves no
/// reply target), so when its run overflows one card the flush must continue
/// top-level too. Before the fix the continuation was never sent and the card
/// stayed at 「部分完成，继续中」 with the ending unstamped.
#[tokio::test]
async fn a_top_level_continuation_keeps_its_chain() {
    let _wd = test_work_dir();
    let resumed = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "跑一下 CI"),
        long_resumed_work(3_100),
    ])
    .with_executions(vec![execution(2_500), execution(4_000)])
    .with_wakes(vec![shell_wake(2_900)]);
    let (_dir, app, _backend, platform) = scripted_app(vec![resumed], Some(SessionStatus::Idle)).await;

    spawn_sync(&app);
    // The first card hands over at 继续中 (never ✅); the long resumed text ties
    // the wait to the top-level continuation that takes the ending.
    wait_for_card_update(
        &platform,
        "the continuation's done card",
        CardUpdates::Latest,
        |card| card_header(card).contains("✅") && card_text(card).contains("很长的回答。"),
    )
    .await;

    // The first card hands over with the standard split header ...
    assert!(
        platform
            .updated_cards()
            .await
            .iter()
            .any(|card| card_header(card).contains("继续中")),
        "the overflowing card hands over: {:?}",
        platform.updated_cards().await
    );
    // ... and the remainder continues in a NEW top-level message that takes
    // the ending — nothing is left at 继续中.
    let sent = platform.sent_cards().await;
    assert!(sent.len() >= 2, "the overflow must continue top-level: {sent:?}");
    let last = platform.updated_cards().await.last().cloned().unwrap();
    assert!(card_header(&last).contains("✅"), "{last}");
    assert!(
        card_text(&last).contains("很长的回答。"),
        "the remainder lands on the continuation: {last}"
    );
}

/// The pinned entry body's two server times: a launch at 13:50 and its Wake at
/// 14:02 — 12 minutes later — so the copy pins as
/// `shell sh_bg · 14:02 · 12m` in any machine timezone.
fn entry_span() -> (i64, i64) {
    let finished = crate::feishu::card::test_local_ms(2026, 9, 29, 14, 2);
    (finished - 12 * 60_000, finished)
}

/// The merged-path entry (ADR-0060, ticket #417): a shell Wake whose work
/// resumes a CARD THAT IS ALREADY LIVE leaves one folded ledger entry at the
/// Wake's moment, before the resumed work — the live row leaves the list and
/// the mechanical completion line becomes the entry's collapsed title, its
/// identity and timing the fold body — so "never silently dropped" does not
/// depend on the model narrating it. A repeated poll must not duplicate it.
#[tokio::test]
async fn a_merged_shell_wake_leaves_one_entry_on_the_live_turn_card() {
    let _wd = test_work_dir();
    let (started, finished) = entry_span();
    let live = SessionTranscript::new(merged_shell_timeline(started, vec![]))
        .with_executions(vec![execution(started + 30_000)])
        .with_background_tasks(vec![background_shell(started)]);
    let (_dir, app, backend, platform) = scripted_app(vec![live], Some(SessionStatus::Busy)).await;

    // The Turn is live: its drain keeps rendering onto the same card, whose
    // ledger lists the run.
    let turn = spawn_turn(&app, ctx("ses_test", "跑一下 CI"));
    wait_for_card_update(&platform, "the live ledger row", CardUpdates::Any, |card| {
        let text = card_text(card);
        text.contains("⏳ 后台任务（1）") && text.contains("· shell：**gh run watch**")
    })
    .await;

    // The shell Wake retires the task and its run resumes on the SAME card
    // (its Execution has not reached a boundary yet).
    script_transcript(
        &backend,
        vec![
            SessionTranscript::new(merged_shell_timeline(
                started,
                vec![assistant(finished + 30_000, "CI 通过了。")],
            ))
            .with_executions(vec![execution(started + 30_000)])
            .with_wakes(vec![shell_wake(finished)]),
        ],
    )
    .await;
    wait_for_card_text(&platform, "CI 通过了。").await;
    wait_for_card_update(
        &platform,
        "the merged completion entry",
        CardUpdates::Any,
        |card| card_text(card).contains("shell 完成"),
    )
    .await;

    let last = platform.updated_cards().await.last().cloned().unwrap();
    let text = card_text(&last);
    assert!(
        text.contains("🔔 shell 完成：gh run watch"),
        "the Wake's own command is the entry's collapsed title: {last}"
    );
    assert!(
        text.contains("shell sh_bg · 14:02 · 12m"),
        "the fold body carries identity and timing (ADR-0060): {last}"
    );
    assert_eq!(text.matches("shell 完成").count(), 1, "exactly one entry: {last}");
    // The entry is one folded collapsible panel, and the live row it retired
    // is gone: one mechanism, not two renderings.
    let entry = body_index(&last, "shell 完成").expect("the entry renders");
    let element = &last["body"]["elements"][entry];
    assert_eq!(
        element::tag(element),
        Some(ElementTag::Panel),
        "the entry is folded: {element}"
    );
    assert_eq!(
        element["expanded"], false,
        "the entry starts collapsed: {element}"
    );
    assert!(
        !text.contains("⏳ 后台任务（"),
        "the retired run leaves the live list: {last}"
    );
    let work = body_index(&last, "CI 通过了。").expect("the resumed work renders");
    assert!(
        entry < work,
        "the entry precedes the work it announces (entry@{entry}, work@{work}): {last}"
    );

    // Later polls over the same read must not duplicate it.
    tokio::time::sleep(Duration::from_millis(80)).await;
    let later = platform.updated_cards().await.last().cloned().unwrap();
    assert_eq!(
        card_text(&later).matches("shell 完成").count(),
        1,
        "a repeated poll must not duplicate the entry: {later}"
    );

    // The PATCH that carried the entry advanced the durable Wake Watermark
    // (ADR-0061): a restart must not re-announce this Wake.
    assert_eq!(
        app.cards_handle()
            .chains
            .announced("ses_test")
            .map(|mark| mark.created_ms),
        Some(finished),
        "a delivered merged entry advances the durable Wake Watermark"
    );

    // Let the run end so the Turn finishes cleanly.
    script_transcript(
        &backend,
        vec![
            SessionTranscript::new(merged_shell_timeline(
                started,
                vec![assistant(finished + 30_000, "CI 通过了。")],
            ))
            .with_executions(vec![execution(started + 30_000), execution(finished + 60_000)])
            .with_wakes(vec![shell_wake(finished)]),
        ],
    )
    .await;
    backend
        .set_session_status("ses_test", Some(SessionStatus::Idle))
        .await;
    let result = tokio::time::timeout(Duration::from_secs(5), turn)
        .await
        .expect("the boundary ends the turn")
        .unwrap();
    result.unwrap();

    // The settled card is a full re-render of the same timeline: the entry is
    // still exactly one, in its place.
    let settled = platform.updated_cards().await.last().cloned().unwrap();
    assert_eq!(
        card_text(&settled).matches("shell 完成").count(),
        1,
        "the settled re-render keeps exactly one entry: {settled}"
    );
    let entry = body_index(&settled, "shell 完成").expect("the entry survives the settle");
    let work = body_index(&settled, "CI 通过了。").expect("the work stays below it");
    assert!(
        entry < work,
        "the entry keeps its place on the settled card (entry@{entry}, work@{work}): {settled}"
    );
}

/// Several completions in one read: each Wake leaves its own entry, in the
/// read's own (transcript) order, even when the task that started first
/// finishes last — and each entry joins its OWN task's identity and span.
#[tokio::test]
async fn several_completions_leave_one_entry_each_in_wake_order() {
    let _wd = test_work_dir();
    // The shell run is the pinned `entry_span()` one: launched at 13:50,
    // completed at 14:02 (`shell sh_bg · 14:02 · 12m`). The subagent starts
    // later but finishes first.
    let (base, shell_wake_at) = entry_span();
    let subagent_wake_at = base + 10 * 60_000; // 14:00, 5m after its own launch
    let timeline = |resumed: Vec<TranscriptMessage>| {
        merged_entry_timeline(
            base,
            vec![
                background_shell_launch(base, "call_bg", "sh_bg", "gh run watch"),
                // The subagent started later but finishes first.
                background_subagent_launch(base + 5 * 60_000, "call_sub", "ses_child", "review the diff"),
            ],
            resumed,
        )
    };
    let shell_task = background_shell(base);
    let subagent_task = BackgroundTask {
        tool: ToolIdentity {
            name: "subagent".into(),
            call_id: "call_sub".into(),
        },
        shell_id: None,
        child_id: Some("ses_child".into()),
        started_at: Some(base + 5 * 60_000),
        ..Default::default()
    };
    let live = SessionTranscript::new(timeline(vec![]))
        .with_executions(vec![execution(base + 30_000)])
        .with_background_tasks(vec![shell_task.clone(), subagent_task.clone()]);
    let (_dir, app, backend, platform) = scripted_app(vec![live], Some(SessionStatus::Busy)).await;
    let turn = spawn_turn(&app, ctx("ses_test", "跑一下 CI"));
    wait_for_card_update(&platform, "both live rows", CardUpdates::Any, |card| {
        card_text(card).contains("⏳ 后台任务（2）")
    })
    .await;

    // The read carries the later-starting subagent's Wake FIRST (it finished
    // first), then the shell's.
    script_transcript(
        &backend,
        vec![
            SessionTranscript::new(timeline(vec![assistant(shell_wake_at + 30_000, "都跑完了。")]))
                .with_executions(vec![execution(base + 30_000)])
                .with_wakes(vec![
                    subagent_wake(subagent_wake_at, "review the diff"),
                    shell_wake(shell_wake_at),
                ]),
        ],
    )
    .await;
    wait_for_card_text(&platform, "都跑完了。").await;

    let last = platform.updated_cards().await.last().cloned().unwrap();
    let text = card_text(&last);
    assert_eq!(
        text.matches("shell 完成").count(),
        1,
        "the shell Wake leaves exactly one shell entry: {last}"
    );
    assert_eq!(
        text.matches("subagent 完成").count(),
        1,
        "the subagent Wake leaves exactly one subagent entry: {last}"
    );
    assert!(
        text.contains("shell sh_bg · 14:02 · 12m") && text.contains("subagent ses_child · 14:00 · 5m"),
        "each entry carries its own identity and span: {last}"
    );
    let subagent = body_index(&last, "subagent 完成").expect("the subagent entry renders");
    let shell = body_index(&last, "shell 完成").expect("the shell entry renders");
    assert!(
        subagent < shell,
        "entries keep the read's order (subagent finished first) (subagent@{subagent}, shell@{shell}): {last}"
    );
    assert!(
        !text.contains("⏳ 后台任务（"),
        "both retired runs leave the live list: {last}"
    );

    // End the turn.
    script_transcript(
        &backend,
        vec![
            SessionTranscript::new(timeline(vec![assistant(shell_wake_at + 30_000, "都跑完了。")]))
                .with_executions(vec![execution(base + 30_000), execution(shell_wake_at + 60_000)])
                .with_wakes(vec![
                    subagent_wake(subagent_wake_at, "review the diff"),
                    shell_wake(shell_wake_at),
                ])
                .with_background_tasks(vec![shell_task, subagent_task]),
        ],
    )
    .await;
    backend
        .set_session_status("ses_test", Some(SessionStatus::Idle))
        .await;
    let result = tokio::time::timeout(Duration::from_secs(5), turn)
        .await
        .expect("the boundary ends the turn")
        .unwrap();
    result.unwrap();
}

/// A subagent Wake merging into a live card leaves an entry whose collapsed
/// title is its own task description, clipped to one short line, and whose fold
/// names the child session.
#[tokio::test]
async fn a_merged_subagent_wake_labels_the_entry_with_its_description() {
    let _wd = test_work_dir();
    let long = "很长的子代理任务描述".repeat(10); // 100 chars: the title clips at 60
    let (started, finished) = entry_span();
    let timeline = |resumed: Vec<TranscriptMessage>| {
        merged_entry_timeline(
            started,
            vec![background_subagent_launch(
                started,
                "call_sub",
                "ses_child",
                &long,
            )],
            resumed,
        )
    };
    let live = SessionTranscript::new(timeline(vec![]))
        .with_executions(vec![execution(started + 30_000)])
        .with_background_tasks(vec![background_shell(started)]);
    let (_dir, app, backend, platform) = scripted_app(vec![live], Some(SessionStatus::Busy)).await;
    let turn = spawn_turn(&app, ctx("ses_test", "跑一下 CI"));
    wait_for_card_text(&platform, "已经交给后台了。").await;

    script_transcript(
        &backend,
        vec![
            SessionTranscript::new(timeline(vec![assistant(finished + 30_000, "子代理跑完了。")]))
                .with_executions(vec![execution(started + 30_000)])
                .with_wakes(vec![subagent_wake(finished, &long)]),
        ],
    )
    .await;
    wait_for_card_text(&platform, "子代理跑完了。").await;

    let last = platform.updated_cards().await.last().cloned().unwrap();
    let clipped = format!("🔔 subagent 完成：{}…", long.chars().take(60).collect::<String>());
    assert!(
        card_text(&last).contains(&clipped),
        "the subagent's description is the collapsed title, clipped to 60 chars: {last}"
    );
    assert_eq!(
        card_text(&last).matches("subagent 完成").count(),
        1,
        "exactly one entry: {last}"
    );
    // The clip holds for the entry itself: the launch panel below may still
    // carry the full description as its input, the title must not.
    let entry = body_index(&last, "subagent 完成").expect("the entry renders");
    let element = &last["body"]["elements"][entry];
    assert_eq!(
        element::tag(element),
        Some(ElementTag::Panel),
        "the entry is folded: {element}"
    );
    assert!(
        !element.to_string().contains(&long),
        "the full label must not leak past the clip: {element}"
    );
    assert!(
        card_text(&last).contains("subagent ses_child · 14:02 · 12m"),
        "the fold names the child session and times: {last}"
    );

    // End the turn: the wake's retirement also releases the background task.
    backend
        .set_session_status("ses_test", Some(SessionStatus::Idle))
        .await;
    script_transcript(
        &backend,
        vec![
            SessionTranscript::new(timeline(vec![assistant(finished + 30_000, "子代理跑完了。")]))
                .with_executions(vec![execution(started + 30_000), execution(finished + 60_000)])
                .with_wakes(vec![subagent_wake(finished, &long)])
                .with_background_tasks(vec![background_shell(started)]),
        ],
    )
    .await;
    let result = tokio::time::timeout(Duration::from_secs(5), turn)
        .await
        .expect("the boundary ends the turn")
        .unwrap();
    result.unwrap();
}

/// The lobby/restart regression (#426, ADR-0066): a RESTART continuation card
/// is sent top-level — it has no reply target at all — and carries the 承接
/// line, which announces its own Wake (so no entry for it). When that card's
/// run yields 「⏳ 等待后台任务」, a later completion Wake resumes IT in place:
/// its entry lands there, before its work, exactly once — where the old split
/// path warned "no reachable reply target" on every pass and the resumed work
/// never rendered. A repeated poll must not duplicate the entry.
#[tokio::test]
async fn a_restart_cards_later_completion_resumes_it_in_place() {
    let _wd = test_work_dir();
    let (started, finished) = entry_span();
    // The first Wake's own work, then the second run's, each with an answered
    // boundary: the first read leaves the follow's task live, the second is the
    // resumed run's true end.
    let timeline = |first: bool, second: bool| {
        let mut resumed = Vec::new();
        if first {
            resumed.push(assistant(started + 120_000, "第一段进展。"));
        }
        if second {
            resumed.push(assistant(finished + 30_000, "第二段进展。"));
        }
        merged_entry_timeline(
            started,
            vec![background_shell_launch(
                started,
                "call_bg",
                "sh_bg",
                "gh run watch",
            )],
            resumed,
        )
    };
    // The restart fixture: no card chain in memory at all.
    let resumed = SessionTranscript::new(timeline(true, false))
        .with_executions(vec![execution(started + 30_000), execution(started + 180_000)])
        .with_wakes(vec![shell_wake(started + 90_000)])
        .with_background_tasks(vec![background_shell(started + 150_000)]);
    let (_dir, app, backend, platform) = scripted_app(vec![resumed], Some(SessionStatus::Idle)).await;
    assert!(
        !Turn::has_card(&app.cards_handle(), "ses_test").await,
        "the restart fixture has no card chain"
    );

    spawn_sync(&app);
    // The restart continuation posts top-level, streams the Wake's work and
    // yields 「⏳ 等待后台任务」 on the task its run left live.
    wait_for_card_update(
        &platform,
        "the restart continuation's waiting card",
        CardUpdates::Latest,
        |card| {
            card_header(card).contains("等待后台任务")
                && card_text(card).contains(WAKE_LEAD)
                && card_text(card).contains("第一段进展。")
        },
    )
    .await;
    let opened = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        !card_text(&opened).contains("shell 完成"),
        "the Wake that opened the card is announced by the 承接 line alone: {opened}"
    );
    let ownership = CardOwnership::read(&app.cards_handle(), &app.waits_handle(), "ses_test").await;
    assert!(
        ownership.routing_label().is_none(),
        "the yielded card is nobody's to render until the next Wake"
    );
    assert_eq!(
        Turn::reply_target(&app.cards_handle(), "ses_test").await,
        None,
        "the top-level restart card has no reply target — the lobby case (#426)"
    );
    let cards_posted = card_posts(&platform).await;

    // The second completion resumes THAT card in place — no reply target
    // exists, and none is needed: the entry and the work land on the card the
    // chain already has.
    script_transcript(
        &backend,
        vec![
            SessionTranscript::new(timeline(true, true))
                .with_executions(vec![execution(started + 30_000), execution(finished + 60_000)])
                .with_wakes(vec![shell_wake(started + 90_000), shell_wake(finished)]),
        ],
    )
    .await;
    wait_for_card_update(
        &platform,
        "the resumed restart card's ending",
        CardUpdates::Latest,
        |card| card_header(card).contains("✅") && card_text(card).contains("第二段进展。"),
    )
    .await;

    assert_eq!(
        card_posts(&platform).await,
        cards_posted,
        "the later completion posts nothing: the chain resumes its own card: {:?}",
        platform.calls.lock().await
    );
    let last = platform.updated_cards().await.last().cloned().unwrap();
    assert_eq!(
        card_text(&last).matches("shell 完成").count(),
        1,
        "the resumed completion leaves exactly one entry: {last}"
    );
    assert!(
        card_text(&last).contains("shell sh_bg · 14:02 · 12m"),
        "the entry carries the retired task's identity and timing: {last}"
    );
    let entry = body_index(&last, "shell 完成").expect("the resumed entry renders");
    let work = body_index(&last, "第二段进展。").expect("the resumed work renders");
    assert!(
        entry < work,
        "the entry precedes its work (entry@{entry}, work@{work}): {last}"
    );

    // Later polls must not duplicate it.
    tokio::time::sleep(Duration::from_millis(80)).await;
    let later = platform.updated_cards().await.last().cloned().unwrap();
    assert_eq!(
        card_text(&later).matches("shell 完成").count(),
        1,
        "a repeated poll must not duplicate the entry: {later}"
    );
}

/// A Wake that is neither a shell nor a subagent completion (a restart notice,
/// an interruption continuation) keeps today's behavior: no entry.
#[tokio::test]
async fn a_restart_or_interrupt_wake_gets_no_entry() {
    let _wd = test_work_dir();
    let (started, finished) = entry_span();
    let live = SessionTranscript::new(merged_shell_timeline(started, vec![]))
        .with_executions(vec![execution(started + 30_000)])
        .with_background_tasks(vec![background_shell(started)]);
    let (_dir, app, backend, platform) = scripted_app(vec![live], Some(SessionStatus::Busy)).await;
    let turn = spawn_turn(&app, ctx("ses_test", "跑一下 CI"));
    wait_for_card_text(&platform, "已经交给后台了。").await;

    // A restart notice and an interruption continuation (the fixtures keep
    // their shell keys, the source is what the rule reads).
    let variants = || {
        let mut restart = shell_wake(finished);
        restart.source = WakeSource::Restart;
        let mut interrupt = shell_wake(finished + 1_000);
        interrupt.source = WakeSource::Interrupt;
        vec![restart, interrupt]
    };
    let resumed = |text: &str| merged_shell_timeline(started, vec![assistant(finished + 30_000, text)]);
    script_transcript(
        &backend,
        vec![
            SessionTranscript::new(resumed("重启后继续。"))
                .with_executions(vec![execution(started + 30_000)])
                .with_wakes(variants()),
        ],
    )
    .await;
    wait_for_card_text(&platform, "重启后继续。").await;

    let last = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        !card_text(&last).contains("shell 完成") && !card_text(&last).contains("subagent 完成"),
        "a restart/interrupt notice gets no entry: {last}"
    );

    // End the turn: its Execution idles after the non-completion Wakes.
    script_transcript(
        &backend,
        vec![
            SessionTranscript::new(resumed("重启后继续。"))
                .with_executions(vec![execution(started + 30_000), execution(finished + 60_000)])
                .with_wakes(variants()),
        ],
    )
    .await;
    backend
        .set_session_status("ses_test", Some(SessionStatus::Idle))
        .await;
    let result = tokio::time::timeout(Duration::from_secs(5), turn)
        .await
        .expect("the boundary ends the turn")
        .unwrap();
    result.unwrap();
}

/// An unnamed Wake (no label in its text) still leaves the entry: the bare
/// completion line as its title, identity and timing in the fold.
#[tokio::test]
async fn an_unnamed_merged_wake_renders_the_bare_title() {
    let _wd = test_work_dir();
    let (started, finished) = entry_span();
    let live = SessionTranscript::new(merged_shell_timeline(started, vec![]))
        .with_executions(vec![execution(started + 30_000)])
        .with_background_tasks(vec![background_shell(started)]);
    let (_dir, app, backend, platform) = scripted_app(vec![live], Some(SessionStatus::Busy)).await;
    let turn = spawn_turn(&app, ctx("ses_test", "跑一下 CI"));
    wait_for_card_text(&platform, "已经交给后台了。").await;

    let mut wake = shell_wake(finished);
    wake.label = None;
    script_transcript(
        &backend,
        vec![
            SessionTranscript::new(merged_shell_timeline(
                started,
                vec![assistant(finished + 30_000, "跑完了。")],
            ))
            .with_executions(vec![execution(started + 30_000)])
            .with_wakes(vec![wake.clone()]),
        ],
    )
    .await;
    wait_for_card_text(&platform, "跑完了。").await;

    let last = platform.updated_cards().await.last().cloned().unwrap();
    let text = card_text(&last);
    assert!(
        text.contains("🔔 shell 完成"),
        "the unnamed Wake renders the bare completion line: {last}"
    );
    assert!(
        !text.contains("🔔 shell 完成："),
        "a bare title carries no dangling label separator: {last}"
    );
    assert!(
        text.contains("shell sh_bg · 14:02 · 12m"),
        "identity and timing survive an unnamed completion: {last}"
    );
    assert_eq!(text.matches("shell 完成").count(), 1, "exactly one entry: {last}");

    // End the turn.
    script_transcript(
        &backend,
        vec![
            SessionTranscript::new(merged_shell_timeline(
                started,
                vec![assistant(finished + 30_000, "跑完了。")],
            ))
            .with_executions(vec![execution(started + 30_000), execution(finished + 60_000)])
            .with_wakes(vec![wake]),
        ],
    )
    .await;
    backend
        .set_session_status("ses_test", Some(SessionStatus::Idle))
        .await;
    let result = tokio::time::timeout(Duration::from_secs(5), turn)
        .await
        .expect("the boundary ends the turn")
        .unwrap();
    result.unwrap();
}

/// Leave `ses_test` with a `Done` card that still owes a split continuation: a
/// pull queue whose continuation create failed, with the run then settling.
/// The queue and its reply target are the only record of that tail.
async fn seed_done_card_owing_a_continuation(app: &Arc<App>, platform: &RecordingPlatform) {
    seed_live_card(app, "ses_test", "om_live").await;
    platform.given_reply_card_outcomes(ReplyOutcome::Failed, 1);
    let cards = app.cards_handle();
    Turn::split_card_chain(
        &cards,
        "ses_test",
        "msg_pull",
        crate::bridge::turn::SplitKind::Pull,
    )
    .await;
    assert!(
        Turn::has_pending_split(&cards, "ses_test").await,
        "the failed continuation leaves its split queued: {:?}",
        Turn::pending_splits(&cards, "ses_test").await
    );
    Turn::set_card_state(&cards, "ses_test", CardState::Done).await;
}

/// A Wake's Fresh arm must not replace a terminal card that still owns a
/// queued continuation (ADR-0100): `pending_split` and its reply target are the
/// only record of the content the chain still owes, so the Wake waits for the
/// continuation to be served. Once it is, the same Wake arms.
#[tokio::test]
async fn a_wake_does_not_replace_a_done_card_that_owes_a_continuation() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    let cards = app.cards_handle();
    seed_done_card_owing_a_continuation(&app, &platform).await;

    let id_before = Turn::card_message_id(&cards, "ses_test").await;
    let reply_before = Turn::reply_target(&cards, "ses_test").await;
    let queue_before = Turn::pending_splits(&cards, "ses_test").await;
    assert_eq!(id_before.as_deref(), Some("om_live"));
    assert!(!queue_before.is_empty(), "the fixture owes a continuation");

    let anchor = turn_anchor(3_000);
    let facts = || ContinuationFacts {
        reply_to: Some("msg_user"),
        chat_id: "chat_1",
        subtitle: "test",
        directory: "/work",
        variant: None,
    };
    let transcript = SessionTranscript::new(vec![user("msg_user", 1_000, "hi")]);
    assert!(
        Turn::arm_wake_continuation(
            &cards,
            "ses_test",
            &anchor,
            &transcript,
            facts(),
            crate::backend::AgentCapabilities::full()
        )
        .await
        .is_none(),
        "a Wake must not replace a card that still owes its queued continuation"
    );
    // The card, its queue and its reply target are untouched.
    assert_eq!(Turn::card_message_id(&cards, "ses_test").await, id_before);
    assert_eq!(Turn::reply_target(&cards, "ses_test").await, reply_before);
    assert_eq!(Turn::pending_splits(&cards, "ses_test").await, queue_before);
    assert_eq!(Turn::card_state(&cards, "ses_test").await, Some(CardState::Done));

    // Serve the queued split: the production flush retries its create.
    Turn::flush_card(&cards, "ses_test").await;
    assert!(!Turn::has_pending_split(&cards, "ses_test").await);

    let armed = Turn::arm_wake_continuation(
        &cards,
        "ses_test",
        &anchor,
        &transcript,
        facts(),
        crate::backend::AgentCapabilities::full(),
    )
    .await
    .expect("the Wake arms once the owed continuation is served");
    assert!(
        card_text(&armed).contains(WAKE_LEAD),
        "the Fresh continuation opens with the 承接 line: {armed}"
    );
    assert!(
        Turn::card_message_id(&cards, "ses_test").await.is_none(),
        "the Fresh arm replaced the served card with its un-sent continuation"
    );
}

/// A Wake's initial send is built before any render pass, so the Fresh arm must
/// seed the attachment's declaration itself (ADR-0106): a client with no plan,
/// compaction or usage posts a card with none of those surfaces, and the stored
/// accumulator carries the declaration the later renders obey.
#[tokio::test]
async fn the_wake_initial_send_carries_the_attachments_capability_declaration() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    let cards = app.cards_handle();
    let anchor = turn_anchor(3_000);
    let facts = ContinuationFacts {
        reply_to: Some("msg_user"),
        chat_id: "chat_1",
        subtitle: "test",
        directory: "/work",
        variant: None,
    };
    let capabilities = crate::backend::AgentCapabilities {
        plan: crate::backend::PlanMode::None,
        compaction: false,
        usage: crate::backend::UsageMode::None,
        ..crate::backend::AgentCapabilities::full()
    };
    let transcript = SessionTranscript::new(vec![user("msg_user", 1_000, "hi")]);
    let armed = Turn::arm_wake_continuation(&cards, "ses_test", &anchor, &transcript, facts, capabilities)
        .await
        .expect("a fresh session's Wake arms");
    assert_eq!(
        Turn::card_capabilities(&cards, "ses_test").await,
        Some(capabilities),
        "the initial card is built from the attachment's declaration, never the full-surface guess"
    );
    let text = card_text(&armed);
    assert!(
        !text.contains("📋"),
        "no plan surface in the initial send: {text}"
    );
    assert!(
        !text.contains("压缩"),
        "no compaction surface in the initial send: {text}"
    );
    assert!(
        !text.contains("📊"),
        "no usage surface in the initial send: {text}"
    );
}

/// The Wake's render probe judges "is there anything new" through the
/// attachment's axes (ADR-0106): a Compaction row is not new content for a
/// client that declares compaction absent, so it must not arm a Fresh card that
/// then renders nothing. The full-capability control proves the fixture really
/// carries that one row.
#[tokio::test]
async fn the_wake_render_probe_consults_the_attachment_axes() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    let cards = app.cards_handle();
    // The compaction sits BEFORE the Wake's anchor, so it can only reach the
    // probe through the session-scoped compaction walk — the path the
    // declaration gates.
    let transcript = SessionTranscript::new(vec![
        compaction_message("msg_cmp", 1_000, "压缩摘要"),
        user("msg_u", 2_000, "做点活"),
    ])
    .with_wakes(vec![shell_wake(3_000)]);
    let anchor = turn_anchor(2_000);

    let full = Turn::wake_continuation(
        &cards,
        "ses_test",
        &transcript,
        &anchor,
        crate::backend::AgentCapabilities::full(),
    )
    .await;
    assert!(
        matches!(full, Some(crate::bridge::turn::WakeContinuation::Fresh { .. })),
        "the full-capability control sees the compaction as new content"
    );

    let without_compaction = crate::backend::AgentCapabilities {
        compaction: false,
        ..crate::backend::AgentCapabilities::full()
    };
    assert!(
        Turn::wake_continuation(&cards, "ses_test", &transcript, &anchor, without_compaction)
            .await
            .is_none(),
        "a client with no compaction surface has no new content, so no Wake card arms"
    );
}

/// Issue #1087's floor: a card that already SHOWS the Wake's resumed work has
/// handed it over, so the Wake step owes nothing — a Fresh card would re-render
/// work the card carries. The card here rendered that work on a read that
/// carried no Wake record at all (the Wake reached a later read), so nothing
/// marked it at render time: the gate's own content diff must, and must say
/// "nothing owed" rather than Fresh.
#[tokio::test]
async fn a_terminal_card_that_already_shows_the_wakes_work_owes_no_continuation() {
    let _wd = test_work_dir();
    let worked = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "跑一下 CI"),
        assistant(2_000, "已经交给后台了。"),
        assistant(3_100, "CI 通过了。"),
    ])
    .with_executions(vec![execution(4_000)]);
    let (_dir, app, _backend, _platform) = scripted_app(vec![worked], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), ctx("ses_test", "跑一下 CI"))
        .await
        .unwrap();
    let cards = app.cards_handle();
    assert_eq!(
        Turn::card_state(&cards, "ses_test").await,
        Some(CardState::Done),
        "the control: the Turn's card ended ✅ over the same work"
    );

    let with_wake = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "跑一下 CI"),
        assistant(2_000, "已经交给后台了。"),
        wake_message(2_900),
        assistant(3_100, "CI 通过了。"),
    ])
    .with_executions(vec![execution(4_000)])
    .with_wakes(vec![shell_wake(2_900)]);
    assert!(
        Turn::wake_continuation(
            &cards,
            "ses_test",
            &with_wake,
            &turn_anchor(1_000),
            crate::backend::AgentCapabilities::full(),
        )
        .await
        .is_none(),
        "a card that already shows the Wake's work owes no continuation"
    );
    assert!(
        Turn::has_handed_over_wake(&cards, "ses_test", "msg_wake_2900").await,
        "the floor records the handoff, so every later pass reads the card as having taken the Wake over"
    );
}

/// `/card` builds its one-shot read with the attachment's declaration
/// (ADR-0106). Without it the read's accumulator sat on the `full()` default,
/// so a compaction-only Wake armed a continuation that then rendered nothing.
#[tokio::test]
async fn a_card_read_seeds_the_attachment_declaration_for_a_wake() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let capabilities = crate::backend::AgentCapabilities {
        compaction: false,
        ..crate::backend::AgentCapabilities::full()
    };
    let mut backend = MockBackend::new(realistic_parts());
    backend.capabilities = capabilities;
    let (app, _platform) = build_app(cfg, backend).await;
    let cards = app.cards_handle();
    assert!(
        Turn::record_idle_card(&cards, "ses_test", "om_read", "msg_card", capabilities).await,
        "the read is installed over the card-less session"
    );
    assert_eq!(
        Turn::card_capabilities(&cards, "ses_test").await,
        Some(capabilities),
        "the idle read carries the attachment's declaration, not the full-surface default"
    );

    let transcript = SessionTranscript::new(vec![
        compaction_message("msg_cmp", 1_000, "压缩摘要"),
        user("msg_u", 2_000, "做点活"),
    ])
    .with_wakes(vec![shell_wake(3_000)]);
    let anchor = turn_anchor(2_000);
    let read_capabilities = Turn::card_capabilities(&cards, "ses_test")
        .await
        .expect("the read's declaration");
    assert!(
        Turn::wake_continuation(&cards, "ses_test", &transcript, &anchor, read_capabilities)
            .await
            .is_none(),
        "a compaction-only Wake has no new content for a client without the surface"
    );
}

/// Issue #1229's decision, at the exact shape the live session had: a job's
/// completion notice is the Wake's OWN content, so an open yielded card must
/// resume in place for it even though `turn_for_user` — the assistant-only Turn
/// membership — sees nothing new. The notice is a `synthetic` message and no
/// assistant message follows it; without the Wake's own content in the diff the
/// decision returns `None` and the notice is dropped.
#[tokio::test]
async fn a_job_notice_alone_resumes_a_yielded_card() {
    const JOB: &str = "video_job_1";
    const PATH: &str = "/tmp/out/live.mp4";
    let _wd = test_work_dir();
    let yielding = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "生成一个视频"),
        assistant(2_000, "已经交给后台了。"),
        video_job_launch(1_500, "call_vid", JOB, PATH),
    ])
    .with_executions(vec![execution(2_500)])
    .with_background_tasks(vec![live_video_job(1_500, JOB, PATH)]);
    let (_dir, app, _backend, _platform) = scripted_app(vec![yielding], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), ctx("ses_test", "生成一个视频"))
        .await
        .unwrap();
    let cards = app.cards_handle();
    assert_eq!(
        Turn::card_state(&cards, "ses_test").await,
        Some(CardState::Waiting),
        "the live video job yields the card"
    );

    let (wake, notice) = video_notice(2_900, JOB, PATH);
    let read = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "生成一个视频"),
        assistant(2_000, "已经交给后台了。"),
        video_job_launch(1_500, "call_vid", JOB, PATH),
        notice,
    ])
    .with_executions(vec![execution(2_500), execution(3_500)])
    .with_wakes(vec![wake]);

    // The control the bug turns on: no assistant message after the notice — the
    // Turn window is the request's own settled messages only.
    assert!(
        read.turn_for_user(&turn_anchor(1_000))
            .messages
            .iter()
            .all(|message| message.time.is_some_and(|time| time.created < 2_900)),
        "no assistant content after the notice"
    );
    assert!(
        matches!(
            Turn::wake_continuation(
                &cards,
                "ses_test",
                &read,
                &turn_anchor(1_000),
                crate::backend::AgentCapabilities::full(),
            )
            .await,
            Some(crate::bridge::turn::WakeContinuation::ResumeInPlace { wake_id: Some(ref id) })
                if id == "msg_wake_2900"
        ),
        "the notice is the Wake's own unrendered content: resume the yielded card in place"
    );
}

/// Issue #1229: a job whose run already carries its durable
/// **Evidence** ending (`已失联`) has no completion entry left to render —
/// [`plan_wake_entries`](crate::bridge::turn::render) suppresses it as the same
/// fact twice (issue #659). The notice alone is then NOT new content: resuming
/// the yielded card would paint 「后台任务完成，继续处理中」 and render nothing
/// under it. The Wake probe must apply the same Evidence gate, with the same
/// run key, so it and the plan cannot disagree.
#[tokio::test]
async fn a_job_notice_for_an_evidence_ended_run_does_not_resume_the_card() {
    const JOB: &str = "video_job_lost";
    const PATH: &str = "/tmp/out/lost.mp4";
    let _wd = test_work_dir();
    let yielding = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "生成一个视频"),
        assistant(2_000, "已经交给后台了。"),
        video_job_launch(1_500, "call_lost", JOB, PATH),
    ])
    .with_executions(vec![execution(2_500)])
    .with_background_tasks(vec![live_video_job(1_500, JOB, PATH)]);
    let (_dir, app, backend, platform) = scripted_app(vec![yielding], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), ctx("ses_test", "生成一个视频"))
        .await
        .unwrap();
    let cards = app.cards_handle();
    assert_eq!(
        Turn::card_state(&cards, "ses_test").await,
        Some(CardState::Waiting),
        "the live video job yields the card"
    );

    let (wake, notice) = video_notice(2_900, JOB, PATH);
    let run = crate::backend::runs::RunKey::of_wake(&wake).expect("the job Wake names its run");
    let read = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "生成一个视频"),
        assistant(2_000, "已经交给后台了。"),
        video_job_launch(1_500, "call_lost", JOB, PATH),
        notice,
    ])
    // No execution boundary past the yield: this read is the notice alone, not
    // the run's true end, so the yielded refresh cannot settle the card either —
    // the only thing that could have moved it is the (suppressed) resume.
    .with_executions(vec![execution(2_500)])
    .with_wakes(vec![wake]);
    // The notice is the ONLY new content: no assistant message follows it, so
    // the Turn window cannot render anything on its own.
    assert!(
        read.turn_for_user(&turn_anchor(1_000))
            .messages
            .iter()
            .all(|message| message.time.is_some_and(|time| time.created < 2_900)),
        "no assistant content after the notice"
    );
    // Control: with no Evidence ending spoken for, this same notice IS content
    // and resumes — so the suppression below is the gate's work, and this test
    // cannot pass with the probe absent.
    assert!(
        matches!(
            Turn::wake_continuation(
                &cards,
                "ses_test",
                &read,
                &turn_anchor(1_000),
                crate::backend::AgentCapabilities::full(),
            )
            .await,
            Some(crate::bridge::turn::WakeContinuation::ResumeInPlace { wake_id: Some(ref id) })
                if id == "msg_wake_2900"
        ),
        "the control: the notice alone resumes when no Evidence ending claims the run"
    );

    // The runtime already declared the run lost: the durable Evidence ending is
    // recorded BEFORE the late notice reaches the read, exactly as a process
    // that saw `已失联` and then a `completed` notice would.
    cards.chains.record_ending(
        "ses_test",
        &run,
        crate::backend::runs::TaskEnding {
            class: crate::backend::runs::TaskEndingClass::Evidence,
            state: crate::backend::runs::TaskEndingState::Shown,
            finished_at: Some(2_500),
            evidence: None,
            identity: crate::backend::runs::TaskRunIdentity {
                tool: Some("video".into()),
                call_id: Some("call_lost".into()),
                started_at: Some(1_500),
                label: Some(PATH.into()),
                ..Default::default()
            },
        },
    );
    assert!(
        Turn::wake_continuation(
            &cards,
            "ses_test",
            &read,
            &turn_anchor(1_000),
            crate::backend::AgentCapabilities::full(),
        )
        .await
        .is_none(),
        "an Evidence-ended run's notice has no entry to render, so it owes no resume"
    );

    // The sync pass reaches the same verdict: the yielded card keeps its wait
    // and is never repainted with the resuming header over an empty body.
    script_transcript(&backend, vec![read]).await;
    spawn_sync(&app);
    wait_for_transcript_reads(&backend, "ses_test", 3).await;
    assert!(
        !platform
            .updated_cards()
            .await
            .iter()
            .any(|card| card_header(card).contains("后台任务完成，继续处理中")),
        "no empty resume header on the yielded card: {:?}",
        platform.updated_cards().await
    );
    assert_eq!(
        Turn::card_state(&cards, "ses_test").await,
        Some(CardState::Waiting),
        "the card keeps its wait"
    );
}

/// Issue #1229 (gate round 2): a run's Wake ending is ONE exactly-once fact
/// (ADR-0080), so two distinct completion Wakes naming the same job both lose
/// their entry once it is SHOWN — [`plan_wake_entries`](crate::bridge::turn::render)
/// skips the second through [`wake_ending_spoken_for`], though that Wake's own
/// id was never announced. The probe must ask the plan's run-level question, or
/// it counts the second notice as content and resumes the card with nothing to
/// render. The control pins the other side: with no ending spoken for, the same
/// notice IS content and resumes.
#[tokio::test]
async fn a_second_wake_for_a_run_whose_wake_ending_is_shown_does_not_resume_the_card() {
    const JOB: &str = "video_job_twice";
    const PATH: &str = "/tmp/out/twice.mp4";
    let _wd = test_work_dir();
    let yielding = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "生成一个视频"),
        assistant(2_000, "已经交给后台了。"),
        video_job_launch(1_500, "call_twice", JOB, PATH),
    ])
    .with_executions(vec![execution(2_500)])
    .with_background_tasks(vec![live_video_job(1_500, JOB, PATH)]);
    let (_dir, app, _backend, _platform) = scripted_app(vec![yielding], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), ctx("ses_test", "生成一个视频"))
        .await
        .unwrap();
    let cards = app.cards_handle();
    assert_eq!(
        Turn::card_state(&cards, "ses_test").await,
        Some(CardState::Waiting),
        "the live video job yields the card"
    );

    // Two DISTINCT completion Wakes for one job run, each with its own notice.
    let (first, first_notice) = video_notice(2_900, JOB, PATH);
    let (second, second_notice) = video_notice(3_100, JOB, PATH);
    let read = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "生成一个视频"),
        assistant(2_000, "已经交给后台了。"),
        video_job_launch(1_500, "call_twice", JOB, PATH),
        first_notice,
        second_notice,
    ])
    .with_executions(vec![execution(2_500)])
    .with_wakes(vec![first, second]);

    // Control: nothing is spoken for yet, so the newest notice is content and
    // the yielded card resumes for it. This assertion also fails if the probe
    // is simply absent, so the gate test cannot pass for the wrong reason.
    assert!(
        matches!(
            Turn::wake_continuation(
                &cards,
                "ses_test",
                &read,
                &turn_anchor(1_000),
                crate::backend::AgentCapabilities::full(),
            )
            .await,
            Some(crate::bridge::turn::WakeContinuation::ResumeInPlace { wake_id: Some(ref id) })
                if id == "msg_wake_3100"
        ),
        "the control: an unspoken-for notice is content and resumes the card"
    );

    // The FIRST Wake's entry was already shown by an earlier card: the run's
    // Wake ending is SHOWN, so the plan suppresses the SECOND Wake's entry too
    // (one ending serves the run, ADR-0080) even though its id was never
    // announced. The probe must agree — otherwise it counts that notice and
    // resumes with nothing to render.
    let run = crate::backend::runs::RunKey::of_wake(&read.wakes[1]).expect("the job Wake names its run");
    cards.chains.record_ending(
        "ses_test",
        &run,
        crate::backend::runs::TaskEnding {
            class: crate::backend::runs::TaskEndingClass::Wake,
            state: crate::backend::runs::TaskEndingState::Shown,
            finished_at: Some(2_900),
            evidence: None,
            identity: crate::backend::runs::TaskRunIdentity {
                tool: Some("video".into()),
                call_id: Some("call_twice".into()),
                started_at: Some(1_500),
                label: Some(PATH.into()),
                ..Default::default()
            },
        },
    );
    assert!(
        Turn::wake_continuation(
            &cards,
            "ses_test",
            &read,
            &turn_anchor(1_000),
            crate::backend::AgentCapabilities::full(),
        )
        .await
        .is_none(),
        "a run whose Wake ending is already shown plans no entry for a second Wake either, so it owes no resume"
    );
}

/// Issue #1229 (gate round 2): a permanently refused resume PATCH must not mark
/// the Wake as handed over. The mark used to land before the flush, so the next
/// poll's probe read the notice as already taken over and returned `None` — the
/// synthetic notice lives outside the assistant Turn window, so no later read
/// could render it. Recording the handoff only on an accepted write (delivered,
/// or owed by the delivery layer) keeps the Wake from being recorded as taken
/// over by a card that never showed it.
#[tokio::test]
async fn a_refused_resume_leaves_the_wake_unhanded_over() {
    const JOB: &str = "video_job_refused";
    const PATH: &str = "/tmp/out/refused.mp4";
    let _wd = test_work_dir();
    let yielding = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "生成一个视频"),
        assistant(2_000, "已经交给后台了。"),
        video_job_launch(1_500, "call_refused", JOB, PATH),
    ])
    .with_executions(vec![execution(2_500)])
    .with_background_tasks(vec![live_video_job(1_500, JOB, PATH)]);
    let (_dir, app, backend, platform) = scripted_app(vec![yielding], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), ctx("ses_test", "生成一个视频"))
        .await
        .unwrap();
    let cards = app.cards_handle();
    assert_eq!(
        Turn::card_state(&cards, "ses_test").await,
        Some(CardState::Waiting),
        "the live video job yields the card"
    );

    let (wake, notice) = video_notice(2_900, JOB, PATH);
    let read = SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "生成一个视频"),
        assistant(2_000, "已经交给后台了。"),
        video_job_launch(1_500, "call_refused", JOB, PATH),
        notice,
    ])
    .with_executions(vec![execution(2_500), execution(3_500)])
    .with_wakes(vec![wake]);
    assert!(
        matches!(
            Turn::wake_continuation(
                &cards,
                "ses_test",
                &read,
                &turn_anchor(1_000),
                crate::backend::AgentCapabilities::full(),
            )
            .await,
            Some(crate::bridge::turn::WakeContinuation::ResumeInPlace { wake_id: Some(ref id) })
                if id == "msg_wake_2900"
        ),
        "the control: the notice alone decides the in-place resume"
    );

    // Feishu permanently refuses the resume's PATCH. The carrier must report
    // the refusal and leave the completion owed, not taken over.
    platform.fail_update(UpdateFailure::Permanent, 1);
    let backend: Arc<dyn crate::backend::Backend> = backend.clone();
    assert!(
        !Turn::resume_yielded_card(
            &cards,
            &backend,
            "ses_test",
            Some("msg_wake_2900"),
            &read,
            jiff::Timestamp::now().as_millisecond(),
        )
        .await,
        "a permanently refused resume write is not accepted"
    );
    assert!(
        !Turn::has_handed_over_wake(&cards, "ses_test", "msg_wake_2900").await,
        "a refused resume must not mark the Wake as handed over: the notice is still owed"
    );
    // A later decision pass must never record the handoff either — the mark is
    // the accepted write's fact, not the decision's. (The card that refused the
    // PATCH keeps its resuming header in memory and the entry stays committed to
    // this accumulator, so the same-card retry is the later card's/restart's
    // claim of the owed entry; the handoff itself must not stand in its way.)
    let _ = Turn::wake_continuation(
        &cards,
        "ses_test",
        &read,
        &turn_anchor(1_000),
        crate::backend::AgentCapabilities::full(),
    )
    .await;
    assert!(
        !Turn::has_handed_over_wake(&cards, "ses_test", "msg_wake_2900").await,
        "no later poll marks a handoff whose write never landed"
    );
}

/// A Wake's Fresh arm must not replace a `LostContact` card that still carries a
/// live Permission/Question: cola lost sight of a run that may still be alive,
/// so the block is still answerable and the takeover would strip it (ADR-0100,
/// ADR-0120 §4 — this ending alone keeps its controls).
#[tokio::test]
async fn a_wake_does_not_replace_a_lost_contact_card_with_a_live_block() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    seed_live_card(&app, "ses_test", "om_live").await;
    let cards = app.cards_handle();
    Turn::add_permission(
        &cards,
        "ses_test",
        &perm_request("per_live", "ses_test", "ls -la"),
        "/work",
    )
    .await;
    Turn::set_card_state(&cards, "ses_test", CardState::LostContact).await;
    assert!(Turn::has_live_interaction(&cards, "per_live").await);

    let anchor = turn_anchor(3_000);
    let facts = ContinuationFacts {
        reply_to: Some("msg_user"),
        chat_id: "chat_1",
        subtitle: "test",
        directory: "/work",
        variant: None,
    };
    let transcript = SessionTranscript::new(vec![user("msg_user", 1_000, "hi")]);
    assert!(
        Turn::arm_wake_continuation(
            &cards,
            "ses_test",
            &anchor,
            &transcript,
            facts,
            crate::backend::AgentCapabilities::full()
        )
        .await
        .is_none(),
        "a Wake must not replace a LostContact card that still keeps a live block"
    );
    assert_eq!(
        Turn::card_message_id(&cards, "ses_test").await.as_deref(),
        Some("om_live"),
        "the LostContact card and its controls stay current"
    );
    assert_eq!(
        Turn::card_state(&cards, "ses_test").await,
        Some(CardState::LostContact)
    );
    assert!(
        Turn::has_live_interaction(&cards, "per_live").await,
        "the permission block survives"
    );
    assert_eq!(
        Turn::live_permissions(&cards, "ses_test").await.len(),
        1,
        "the permission is still answerable"
    );
}

/// A bare actionable `Error`/`Unreceived` card owns a Continue/重新发起 button,
/// but its step is over: ADR-0120 retired "every terminal card is
/// un-supersedable", so the Wake's Fresh arm replaces it instead of deferring
/// the completion forever. The old button's click then reaches a successor that
/// no longer matches: Continue is refused with a typed `WrongState`, and the
/// 重新发起 verb answers its own toast — never silence. (`LostContact` is the one
/// ending that still blocks; see the test above.)
#[tokio::test]
async fn a_wake_replaces_a_bare_actionable_terminal_card() {
    for state in [CardState::Error, CardState::Unreceived] {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let mut backend = MockBackend::new(realistic_parts());
        backend.fail_prompts(1, "simulated failure");
        let (app, _platform) = build_app(cfg, backend).await;
        seed_session(&app, "ses_test", &fixture_dir("work")).await;

        // A real failed Turn records the prompt and ends on an actionable card;
        // the state loop below re-labels that same accumulator.
        app.handle_message(incoming(
            "msg_user".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "hi".into(),
            None,
        ))
        .await;
        let cards = app.cards_handle();
        tokio::time::timeout(Duration::from_secs(5), async {
            wait_for("the failed Turn ends on an Error card", || async {
                if Turn::card_state(&cards, "ses_test").await == Some(CardState::Error) {
                    Some(())
                } else {
                    None
                }
            })
            .await
        })
        .await
        .expect("the failed Turn ends on an Error card");
        let id_before = Turn::card_message_id(&cards, "ses_test").await;
        assert!(id_before.is_some(), "the recovery card was sent");
        Turn::set_card_state(&cards, "ses_test", state.clone()).await;
        let anchor = turn_anchor(1_000);
        Turn::set_turn_anchor(&cards, "ses_test", &anchor).await;

        let facts = ContinuationFacts {
            reply_to: Some("msg_user"),
            chat_id: "chat_1",
            subtitle: "test",
            directory: "/work",
            variant: None,
        };
        let transcript = SessionTranscript::new(vec![user("msg_user", 1_000, "hi")]);
        assert!(
            Turn::arm_wake_continuation(
                &cards,
                "ses_test",
                &anchor,
                &transcript,
                facts,
                crate::backend::AgentCapabilities::full()
            )
            .await
            .is_some(),
            "{state:?}: a terminal card's own recovery button no longer defers the Wake"
        );
        assert!(
            Turn::card_message_id(&cards, "ses_test").await.is_none(),
            "{state:?}: the Fresh arm replaced the ending with its un-sent continuation"
        );
        assert_eq!(
            Turn::card_state(&cards, "ses_test").await,
            Some(CardState::Loading),
            "{state:?}: the successor is the fresh continuation, not the ending"
        );
        if state == CardState::Unreceived {
            // The 重新发起 verb is where that button lands: its claim finds no
            // Unreceived card and answers its own toast (ADR-0120 retired the
            // silent click).
            let result = app
                .host_action(serde_json::json!({ "action": "resume", "session_id": "ses_test" }))
                .await
                .expect("the replaced 重新发起 button is answered, never silent");
            assert_eq!(
                result.toast.as_deref(),
                Some("这张卡已经不能重新发起了，请重新发送消息"),
                "{state:?}: the stale 重新发起 click is refused with its own toast"
            );
        } else {
            assert!(
                matches!(
                    Turn::claim_continue_card(&cards, "ses_test", &anchor).await,
                    Err(crate::bridge::turn::ContinueClaimError::WrongState)
                ),
                "{state:?}: the old Continue click reaches a typed WrongState refusal"
            );
        }
    }
}

/// Issue #599: a subagent report is a completion only when its own notice no
/// longer says its work is running. The pending report must leave the card
/// waiting (no `🔔 subagent 完成`, the subagent row still live); the terminal
/// report is the one that renders the entry and settles the card.
#[tokio::test]
async fn a_pending_subagent_report_keeps_the_card_waiting_until_the_terminal_one() {
    let _wd = test_work_dir();
    let (_dir, app, backend, platform) =
        scripted_app(vec![yielding_subagent_transcript()], Some(SessionStatus::Idle)).await;

    Turn::run(&app.turn_handles(), ctx("ses_test", "审阅一下 diff"))
        .await
        .unwrap();
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Waiting),
        "the backgrounded subagent holds the yielded card"
    );

    // The child's first idle: it is still working on its own background job.
    script_transcript(&backend, vec![pending_subagent_read()]).await;
    spawn_sync(&app);
    wait_for_card_text(&platform, "还在等它").await;

    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Waiting),
        "a pending report is progress, not an ending"
    );
    let pending_cards = platform.updated_cards().await;
    assert!(
        pending_cards
            .iter()
            .all(|card| !card_text(card).contains("subagent 完成")),
        "no completion entry while the child's work is still running: {pending_cards:?}"
    );
    assert!(
        pending_cards
            .iter()
            .any(|card| card_text(card).contains("subagent")),
        "the live subagent row stays on the card: {pending_cards:?}"
    );

    // The child's terminal report.
    script_transcript(&backend, vec![terminal_subagent_read()]).await;
    wait_for_card_text(&platform, "子任务完成了").await;
    wait_for_card_header(&platform, "✅").await;

    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Done)
    );
    let last = platform.updated_cards().await.last().cloned().unwrap();
    assert_eq!(
        card_text(&last).matches("subagent 完成").count(),
        1,
        "exactly one completion entry, at the terminal report: {last}"
    );
}
