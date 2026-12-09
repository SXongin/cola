# A restart-finalized orphan is an interrupted step

> **Amends ADR-0120** (its `Interrupted` enumeration now includes a run the
> server finalized as `aborted` after a restart) and **ADR-0057**'s V2 pin (the
> live artifact moves from 2.4.4 to 2.4.6). Issue #1331.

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
  completion notice.
- A Host on 2.4.4 or older keeps the ✅ and the manually re-sent message.
- The live suite proves the new shape; the old shape has no live evidence
  (unit fixtures still cover the neutral projection), which is the same
  trade-off every pin bump makes.
- The next V2 pin bump inherits a contract where a same-id re-post can change
  exactly one row (the orphan's finalize) before it becomes a pure no-op.

## References

- #1331 — the decision this adopts; #1330 — the bump that found it.
- ADR-0057 — the live contract suite; ADR-0120 — Retry retires in favour of
  Continue; ADR-0059 — the settle decision the ending goes through.
