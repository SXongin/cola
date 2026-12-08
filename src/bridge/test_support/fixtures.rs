//! Typed transcript, task and wake fixtures shared by every bridge test.

use super::*;

/// One typed transcript message for view-shaped fixtures (spec #332): identity,
/// role, server time (completed at creation) and the given parts. `created:
/// None` models a message the payload carried no time for. Shared by the
/// snapshot, external and mock-backend test surfaces so their typed fixtures
/// cannot drift.
pub(crate) fn typed_message(
    id: &str,
    role: MessageRole,
    created: Option<i64>,
    parts: Vec<Part>,
) -> TranscriptMessage {
    TranscriptMessage {
        id: MessageId::new(id),
        role,
        time: created.map(|created| MessageTime {
            created,
            completed: Some(created),
        }),
        model: None,
        tokens: None,
        error: None,
        parts,
    }
}

/// One assistant message carrying TWO text parts at the SAME server time
/// (spec #561, review #569): the shape whose merge used to lose the second
/// part's identity, and whose card must still show each part exactly once.
pub(crate) fn two_parts_at_one_time(first: &str, second: &str) -> crate::backend::TranscriptMessage {
    typed_message(
        "msg_a_2000",
        crate::backend::MessageRole::Assistant,
        Some(2_000),
        vec![
            Part::Text(crate::backend::TextPart {
                text: first.to_string(),
                started_at: Some(2_000),
            }),
            Part::Text(crate::backend::TextPart {
                text: second.to_string(),
                started_at: Some(2_000),
            }),
            Part::StepFinish(crate::backend::StepFinish {
                reason: crate::backend::FinishReason::Stop,
            }),
        ],
    )
}

/// One completed auto **Compaction** on a message of its own — the neutral typed
/// shape V2 persists (ADR-0082), with its server time on the MESSAGE (a part
/// carries none). Shared by the bridge test surfaces, so the fixture a
/// compaction-only transcript is scripted from cannot drift; a test needing a
/// running, failed or usage-carrying fact builds its own.
pub(crate) fn compaction_message(id: &str, created: i64, summary: &str) -> TranscriptMessage {
    typed_message(
        id,
        MessageRole::Other("compaction".into()),
        Some(created),
        vec![Part::Compaction(Compaction {
            status: CompactionStatus::Completed,
            reason: CompactionReason::Auto,
            summary: summary.to_string(),
            usage: None,
            error: None,
            recent: "读者已经读过的最近对话".to_string(),
        })],
    )
}

/// One typed text part — the common content of the view-shaped fixtures.
pub(crate) fn text_part(text: &str) -> Part {
    Part::Text(TextPart {
        text: text.to_string(),
        started_at: None,
    })
}

/// One typed tool part — name, correlation id, status, raw input and a single
/// text output block: the shape most fixtures need. Fixtures that exercise
/// metadata, richer output blocks or server times build the call directly.
pub(crate) fn tool_part(
    name: &str,
    call_id: &str,
    status: ToolStatus,
    input: serde_json::Value,
    output: &str,
) -> Part {
    Part::Tool(ToolCall {
        identity: ToolIdentity {
            name: name.to_string(),
            call_id: call_id.to_string(),
        },
        status,
        started_at: None,
        input: Some(input),
        metadata: None,
        output: ToolOutput {
            raw: Some(serde_json::Value::String(output.to_string())),
            blocks: vec![ContentBlock::Text(output.to_string())],
            error: None,
        },
        ..ToolCall::default()
    })
}

/// A fixture Turn anchor: a message identity together with its server time,
/// one fact (spec #332).
pub(crate) fn turn_anchor(created_ms: i64) -> TurnAnchor {
    TurnAnchor {
        message_id: MessageId::new(format!("msg_anchor_{created_ms}")),
        created_ms,
    }
}

/// One fixture Execution boundary at `ended_ms` — the durable `idle` marker of
/// a busy period (ADR-0059). Shared by every test that scripts a V2 read, so
/// the background-task/wake fixtures below cannot drift from it.
pub(crate) fn execution(ended_ms: i64) -> Execution {
    Execution {
        id: MessageId::new(format!("msg_idle_{ended_ms}")),
        ended_ms: Some(ended_ms),
        outcome: ExecutionOutcome::Succeeded,
    }
}

/// The live Background Task a backgrounded shell started at `started_at` —
/// the fixture [`shell_wake`] retires.
pub(crate) fn background_shell(started_at: i64) -> BackgroundTask {
    BackgroundTask {
        tool: ToolIdentity {
            name: "shell".into(),
            call_id: "call_bg".into(),
        },
        shell_id: Some("sh_bg".into()),
        child_id: None,
        started_at: Some(started_at),
        ..Default::default()
    }
}

/// A launch as a read still carries it: the launching tool call, its
/// shell/child ids and its start clock. Shared so the Task Run Id resolution
/// tests (`bridge::tasks::model`) and the Chain Records ending tests
/// (`bridge::chain::records`) pin one fixture instead of two drifting copies.
pub(crate) fn launch_task(call_id: &str, shell_id: Option<&str>, child_id: Option<&str>) -> BackgroundTask {
    BackgroundTask {
        tool: ToolIdentity {
            name: "shell".into(),
            call_id: call_id.into(),
        },
        shell_id: shell_id.map(str::to_string),
        child_id: child_id.map(str::to_string),
        started_at: Some(1_000),
        ..Default::default()
    }
}

/// The shell Wake that retires [`background_shell`], carrying the command
/// label the Wake's own text names.
pub(crate) fn shell_wake(created_ms: i64) -> Wake {
    Wake {
        id: MessageId::new(format!("msg_wake_{created_ms}")),
        created_ms: Some(created_ms),
        source: WakeSource::Shell,
        shell_id: Some("sh_bg".into()),
        job_id: Some("sh_bg".into()),
        child_id: None,
        state: Some("completed".into()),
        label: Some("gh run watch".into()),
    }
}

/// The synthetic message [`shell_wake`] is decoded from: the real read carries
/// the Wake's own message (V2's `synthetic` type, never a User role, so it
/// cannot become a Turn anchor), between the work that backgrounded the task
/// and the work the Wake resumed. A card's "does it already show this Wake's
/// work" answer is read from the read's message positions (issue #1087), so a
/// fixture that models the absorbed Wake must carry the message.
pub(crate) fn wake_message(created_ms: i64) -> TranscriptMessage {
    typed_message(
        &format!("msg_wake_{created_ms}"),
        MessageRole::Other("synthetic".into()),
        Some(created_ms),
        vec![text_part(&format!(
            "<shell shellID=\"sh_bg\" command=\"gh run watch\" state=\"completed\">{created_ms}</shell>"
        ))],
    )
}

/// A subagent completion Wake with the task description its text names, for
/// the completion entry's title (`🔔 subagent 完成：…`).
pub(crate) fn subagent_wake(created_ms: i64, description: &str) -> Wake {
    Wake {
        id: MessageId::new(format!("msg_wake_sub_{created_ms}")),
        created_ms: Some(created_ms),
        source: WakeSource::Subagent,
        shell_id: None,
        job_id: None,
        child_id: Some("ses_child".into()),
        state: Some("completed".into()),
        label: Some(description.into()),
    }
}

/// The one user-facing marker a Wake continuation opens with (the 承接 line) —
/// what the platform-call helpers key on to recognise a continuation card.
pub(crate) const WAKE_LEAD: &str = "已恢复执行";

/// The neutral receipt the Wake-less RESIDUAL continuation opens with (spec
/// #602, ticket #606): content the Backend wrote after the run reported idle
/// renders honestly — never the Wake's 「已恢复执行」 receipt, because nothing
/// resumed. Kept in lockstep with `turn::RESIDUAL_RECEIPT` by the residual
/// tests (the production copy is the source of truth).
pub(crate) const RESIDUAL_LEAD: &str = "还有更新";
