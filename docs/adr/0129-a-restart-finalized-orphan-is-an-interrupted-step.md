# A restart-finalized orphan is an interrupted step

> **Amends ADR-0120** (its `Interrupted` enumeration now includes a run the
> server finalized as `aborted` after a restart) and **ADR-0057**'s V2 pin (the
> live artifact moves from 2.4.4 to 2.4.6). Issue #1331.
>
> **Amended 2026-12-09 (trigger probe)**: the finalizing touch is that
> session's next prompt — a fresh id works — or a same-id re-post; not the
> restart, and not within the 17 s of idle measured. An interrupt alone does
> not. cola's read-only recovery (reap/follow) issues neither, so a normally
> recovered orphan still ends `Done` (✅); the ⏸ in §Consequences needs the
> finalization to land before cola settles the card. The `Unreceived` resume
> path is outside this claim.

## Context

ADR-0120 classifies an `aborted` step as `Interrupted`, never `Error`. A V2
server killed mid-run used to leave the assistant row unfinished — no `finish`,
its tool still `running` — while a fresh process reported the session idle. That
orphan read as an unfinished Turn, and the shared settle decision ended it
`Done` (✅) on the next idle read; the panel showed 「⚠️ 状态未知」 and there was no
recovery action.

OpenCode 2.4.5 changed the server contract ("interrupted or broken provider
streams no longer leave steps open"). The orphan is still unfinished at rest
after the restart, but the **next same-id re-post** finalizes it: the assistant
row gains `finish="error"`, `error={type:"aborted", message:"Step interrupted"}`
and a completion time, while its tool stays `running`. Exactly one idle event
is appended, no new assistant row is produced and the model is not called; a
second re-post is a pure no-op. The live chain pins this on 2.4.6
(`live_v2_scripted_retry_id_chain`).

## Decision

1. **The finalized orphan is classified by the neutral kind, like any aborted
   step:** `MessageErrorKind::Aborted` → `Disposition::Interrupted`
   (「⏸ 已中断」, grey, silent) and it offers **Continue**. It is never `Error`.
   No production code changes: the V2 decoder already turns `finish` into a
   terminal `StepFinish` and `error.type` into the kind (ADR-0120 §5).
2. **The server owns the settlement.** cola does not synthesize one from a
   shape the server never wrote: a server before 2.4.5 leaves the row
   unfinished and the Turn still ends `Done` (✅). That asymmetry is accepted;
   hosts running those versions keep today's behavior.
3. **The tool panel is not an ending.** The finalized orphan's tool stays
   `running`; the panel renders its unsettled state per ADR-0120 §1 and the
   card ends by the Turn's own fact.
4. **The id stays the admission key.** `reuse_continues_an_admitted_turn` stays
   false on V2: the finalizing re-post settles or no-ops, it never resumes the
   run, so Continue keeps minting a fresh id (ADR-0120 §2).
5. **The live pin moves to 2.4.6** (version and artifact digest together,
   ADR-0047), and the orphan cell asserts the contract above. Running the suite
   against an older V2 binary fails by design — the pin is the artifact CI
   proves.

## Consequences

- A Host whose server dies mid-turn on 2.4.5+ ends the card 「⏸ 已中断」 with
  Continue, instead of a ✅ that claimed the Turn completed; silent, with no
  completion notice. **(Narrowed by the 2026-12-09 Amendment below: the crash
  alone does not end ⏸; the read-only recovery still settles ✅ unless a
  finalizing touch lands before cola settles the card.)**
- A Host on 2.4.4 or older keeps the ✅ and the manually re-sent message.
- The live suite proves the new shape; the old shape has no live evidence
  (unit fixtures still cover the neutral projection), which is the same
  trade-off every pin bump makes.
- The next V2 pin bump inherits a contract where a same-id re-post can change
  exactly one row (the orphan's finalize) before it becomes a pure no-op.

## Amendment

**2026-12-09 — when the finalization actually happens (2.4.6).** The Context
above reaches it through the same-id re-post; a probe against the pinned binary
measured what issues it, and it narrows the first consequence:

- after the restart the row stays unfinished through the 17 s of idle measured
  — the probe saw no boot-time scan in that window;
- the next **prompt in that session** finalizes it, and a **fresh** id works as
  well as the same-id re-post (this is what the next user message does);
- an **interrupt alone does not** finalize it (same probe);
- cola's **read-only** recovery issues no finalizing touch: the reap and the
  follow only read, so they settle the unfinished Turn `Complete` → `Done` (✅);
  Continue mints a fresh id, which is a prompt.

The V2 `Unreceived` resume path (`interrupt` + `resume`) is deliberately outside
this statement. A probe that queued a steer behind the crashed turn found the
queue gone across the restart (the resume answered 404) and the orphan
untouched, so it did not reproduce a finalizing resume; whether a queued message
that survives a restart can finalize an earlier orphan is not measured here.

So the ⏸ ending is reachable when the orphan is finalized *before* cola settles
the card — for example, another client sends the session's next message inside
the observation window — not because the server died. The decision stands: a
finalized orphan is `Interrupted`, never `Error`; only the reachability claim is
narrowed.

Measured with a scratch copy of the live harness on
`@opencode/cli-linux-x64@2.4.6`; no committed test pins the trigger yet.

## References

- #1331 — the decision this adopts; #1330 — the bump that found it.
- ADR-0057 — the live contract suite; ADR-0120 — Retry retires in favour of
  Continue; ADR-0059 — the settle decision the ending goes through.
