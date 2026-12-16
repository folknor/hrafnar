# Turn claims: the design for bz 30 to 33

Sparred to consensus with codex (session 01a235c2-22b5-70c0-aedc-345d784df1bb).
Transient plan; the durable rules go on the code and in reference/.

## The gap

Nothing tied a receipt that can authorize a resume to positive evidence that
the run's processes and nested runs are over. Every guard was installed after
something went wrong, so the write whose failure issue 33 describes left the
session unguarded, and markers, which `read_live` reclaims once owner and
keeper are gone, were doing a gate's job.

## Claims

- `fences/SESSION/LAUNCH.claim`: owned by the launch (the hrafnar process),
  one per session for the launch's whole life. Content: owner identity,
  launch id, state `held` or `blocked` with a reason.
- Taken under the session flock (`inflight/SESSION.launch`, never unlinked),
  check-then-write; another claim found means refuse without writing.
- Rule R: before `go` of every `SessionStart::Resume` (message, auto-resume,
  grok wake). Failure refuses the launch.
- Rule F: a fresh-produced id (codex learned id, grok echo) is bound at the
  first of internal reuse or publication: end of `harness::invoke` for a fresh
  start, grok alias site before any wake. Also checks no sidecar row exists
  for it. Failure marks the result hrafnar-failed and vetoes recovery and the
  sidecar row.
- Rule A: before every sidecar append, the row's session must be claimed by
  this launch, else no row.
- Release: at launch end, after every invocation, receipt and broker shutdown.
  Removed only if the launch-wide verdict is positive: every keeper
  obligation resolved clean (never-sent-go counts clean), every nested
  settlement positive, every owed sidecar row written. Otherwise rewritten to
  `blocked` with the reason. Forced exits release nothing; a gone owner's
  claim refuses until the operator removes it.
- Markers are liveness and interrupt targeting only.

## Steering

- `message` loops in short flock transactions: live marker (not one whose run
  has a terminal receipt) -> interrupt or wait, at most one run per message,
  recovery replacement observe-only; held claim of a live owner without a
  marker -> bounded wait; blocked or gone-owner claim -> refuse; no claim ->
  claim and launch.
- `interrupt` waits for the claim disposition after the receipt and prints
  the blocked reason instead of the resume hint. So do `render_result` and
  the graceful-stop hint in `run_launch`.

## Issue 30

Lineage env carrying ancestor run ids, their predecessors and ancestor launch
ids. A marker or claim in the lineage refuses before any wait, in message and
interrupt. All steering waits are stop-aware.

## Evidence and seals

- Per-invocation sink: obligation registered at `contained::spawn`, resolved
  by finish or Drop; absent verdict is unclean.
- Seal: schema bumped; `settled` = broker settled and launch-wide teardown
  and nested verdict positive. One terminal publisher; the supervisor's
  graceful stop waits for the main flow's seal, a second signal forces exit
  without one.
- Parent nested settlement: relays reaped, and each child launch naming one
  of its runs sealed settled, or reaped with a cleanly read journal holding
  no Attempt line.
- Grok: before every wake, the cumulative sink clean and the previous wake's
  settlements positive.

## Stated consequences

- A nested launch that does not finish within the settle budget after its
  parent turn ends, or is forced, leaves the parent blocked for the operator.
- A dirty launch blocks every session it claimed.

## Follow-ups

- Mutual cross-tree steering wait graph.
- Collecting stale launch lock files safely.
- Stale: the Claims section says the session flock is "never unlinked", but
  the lock's holder now unlinks it on release, still holding it; the settled
  fact is in `reference/steering.md`. Reword that line.
