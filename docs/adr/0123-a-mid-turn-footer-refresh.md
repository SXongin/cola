# A mid-turn HEAD change refreshes the Turn Footer

**Amends**: ADR-0019 (work context captured at turn start and refreshed at turn
end). Issue #1219.

## Context

ADR-0019 captures the footer's branch and dirty marker before the prompt and
re-reads them before the final flush. A long Turn that runs `git switch`
mid-turn therefore kept showing the branch it started on until the Turn ended;
the user could read it as "the AI is still on the wrong branch".

Two constraints shaped the fix. The issue rejects a branch-only refresh: the ⚠
must always describe the tree of the branch displayed beside it, so both halves
have to come from one snapshot. And a full `read_state` costs a
`git status --porcelain`, which scans the worktree and takes the index lock —
too expensive to run on the render cadence while the AI is running its own git
commands.

## Decision

**1. A cheap HEAD probe decides when to pay for a full read.**
`git::probe_head` runs `git rev-parse --abbrev-ref HEAD` and
`git rev-parse HEAD` only: the branch display the footer shows (the short hash
when detached) plus the full commit hash. It never runs `status` and never opens
the index. When either value differs from the card's last full snapshot, ONE
`git::read_state` runs and `apply_git_state` swaps branch, commit, dirty and the
linked-worktree marker as one unit. A failed read keeps the previous snapshot.

**2. The probe is its own task, live for the whole Turn.** It is spawned when
the Turn's start capture lands and stopped when the drain ends, before
finalization's own end-of-turn read. It therefore covers the prompt call even
when that call stays pending after the run started (the run can be live before
the submit returns), and a stalled drain read cannot delay it.

**3. The refresh promise is 30 s (the issue's upper option).** The cadence is
`work_context_probe_ms`, 10 s by default, and each git read the probe makes is
bounded at 5 s (`WORK_CONTEXT_READ_BOUND`), so a switch is picked up within one
cadence plus two bounded reads — 20 s worst case, inside 30 s. A timed-out read
keeps the last snapshot and the next cadence retries.

**4. The dirty marker still describes one snapshot, not real time.** A
HEAD-only change (a commit) refreshes the tree too, because the probe compares
the commit hash. A dirty-only change with an unchanged HEAD (a stash, an edit,
`git add`) is not detected and waits for the turn-end read; buying that would
mean the `status` scan this design exists to avoid.

## Consequences

- A live Turn's cost goes from two full reads to two full reads plus a
  `rev-parse` pair every 10 s; `status` runs only when HEAD moved.
- The footer's ⚠ always sits beside the branch of its own snapshot; a mid-turn
  switch can no longer show the old branch, and a mid-turn commit clears the
  marker.
- Non-git directories and an unborn HEAD keep the probe a no-op; detached HEAD
  and the linked-worktree marker behave as ADR-0019 records.
- The probe's task is aborted at the drain's end; an in-flight git child is
  killed with it (`kill_on_drop`).
