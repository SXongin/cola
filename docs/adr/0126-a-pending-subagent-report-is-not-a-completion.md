# A pending subagent report is not a completion

> **Amends ADR-0080's Wake ending** (a Wake completion is what records an
> ending) and **ADR-0073's child-evidence matrix** (a terminal child transcript
> retires the run). The rest of both decisions stands.

## Context

OpenCode 2.3 changed the subagent contract: a subagent reports to its parent on
**every** idle, not only when it finishes ([#63209]). When the child's own
background work is still outstanding, that report says so twice over — its tag
carries `state="running"` and its body lists the work under `Background work
still running:` — while the message's `metadata.state` stays the **job's**
status, `completed` ([#63675], [#64026]). The job really did end; the child has
not.

cola read the metadata, so every such report retired the subagent's run: the
live row vanished and the card inserted `🔔 subagent 完成` while the child was
still working. The child's later real report carried the same child id, and
ADR-0080/#659 correctly suppressed it as the same run's second ending — so the
false entry was the only one the card ever showed. The parent was no longer
orphaned (the report wakes it, and the final report does arrive), but the card
lied for the whole continuation and could settle ✅ during the gap between the
child's own background job ending and its resumed turn starting (issue #599).

The state is derivable from the notice itself and needs no new durable field:
the latest report for a child says whether that child is still working.

[#63209]: https://github.com/anomalyco/opencode/pull/63209
[#63675]: https://github.com/anomalyco/opencode/pull/63675
[#64026]: https://github.com/anomalyco/opencode/pull/64026

## Decision

**1. The notice's own tag is the reported state.** `decode_wake` reads
`state` from the notice's opening tag (`<subagent … state="…">` on 2.3,
`<background-result kind="subagent" … state="…">` on 2.4) and falls back to
`metadata.state` only when the tag names none. `Wake::reports_pending_work()` is
`state == "running"`.

**2. A pending report retires nothing and owes no entry.** `Wake::retires`
returns false for it, so the task stays on the live list and the parent card
keeps yielding 「⏳ 等待后台任务」 across the child's continuation;
`wake_completion_entry` returns `None`, so no `🔔` entry and no Wake ending is
recorded. The later terminal report is then the run's first — and only —
completion.

**3. The child's latest pending report outranks terminal child evidence.** A
child that idles while its own work runs ends a Turn, so a terminal read of its
newest assistant message is not its ending. `SessionTranscript::
child_notice_pending` answers from the last notice naming the child; a
`Terminal` verdict is ignored for it (ADR-0073's matrix). `Gone` still retires:
a deleted session cannot resume. The evidence read is still spent — that is how
a deletion is discovered — but its marker is not rendered as
`⚠️ 状态待确认`, because the child is making progress, not unconfirmable.

## Consequences

- One completion entry, clocked by the terminal report, and a live subagent row
  until then. The card keeps saying 等待后台任务 through the child's
  continuation instead of settling ✅ and resuming later.
- A pending child costs one bounded child-evidence read per reconcile cycle
  (the existing per-suspect budget), because the read is also the only `Gone`
  exit. A child deleted while pending still ends its run.
- The remaining wait is a terminal report lost while the child session still
  exists. Upstream records every report in a durable outbox and recovers it, so
  this is the same lost-database class as a lost Wake; the ⚠️/cleanup exit can
  gain a grace rule if it is ever observed, rather than trading a healthy long
  run back into a false `⚠️ 状态待确认` (#1178).
- A payload that records only `metadata.state` keeps the old behavior: no tag,
  no pending verdict. That is the pre-2.3 shape, where a report only meant
  "finished".
- The pending state lives only in the read (the notice is durable transcript
  content), so it survives a restart with no migration or new Chain Record
  field.
