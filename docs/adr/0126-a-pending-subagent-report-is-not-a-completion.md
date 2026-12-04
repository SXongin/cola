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
`metadata.state` only when the tag names none. Only a **subagent** notice has
this second state; a shell's notice keeps `metadata.state`, so a tag quoted in
a shell body cannot flip it. `Wake::reports_pending_work()` is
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
child_notice_pending` answers from the last notice naming the child, bounded by
the run's start (a pre-launch notice on a reused child is an earlier run's); a
`Terminal` verdict is ignored for it (ADR-0073's matrix). `Gone` still retires:
a deleted session cannot resume. The evidence read is still spent — that is how
a deletion is discovered — and its marker is hidden from the row only while
the child owns a **running** background job (`busy_sessions`, the job list's
session ids): that is proof the child is working, not an unconfirmable run. A
stale pending notice with no running job falls back to `⚠️ 状态待确认` and the
cleanup button, so the wait keeps its exit.

## Consequences

- One completion entry, clocked by the terminal report, and a live subagent row
  until then. The card keeps saying 等待后台任务 through the child's
  continuation instead of settling ✅ and resuming later.
- A pending child costs one bounded child-evidence read per reconcile cycle
  (the existing per-suspect budget), because the read is also the only `Gone`
  exit. A child deleted while pending still ends its run.
- A terminal report lost while the child session still exists does not wedge
  the card: the moment the child owns no running job and the runtime reports
  it inactive, the row falls back to `⚠️ 状态待确认` and the cleanup button ends
  the wait. It does not retire on the terminal read alone, because a child
  between its own background job and its resumed turn looks the same for a
  moment; the marker is the honest state, not an ending.
- The runtime's job list is the second source: `busy_sessions` comes from
  ADR-0118's running job rows, so the verdict costs no new request. A failed
  job read keeps its rows but caches **no** busy set: it proves no liveness,
  and a set kept across failures could outlive the job it names and hide the
  cleanup exit. The marker may therefore show for a healthy child on a failed
  read — the safe direction, bounded by the next successful read.
- A payload that records only `metadata.state` keeps the old behavior: no tag,
  no pending verdict. That is the pre-2.3 shape, where a report only meant
  "finished".
- The pending state lives only in the read (the notice is durable transcript
  content), so it survives a restart with no migration or new Chain Record
  field.
