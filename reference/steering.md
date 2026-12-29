# How message and interrupt coordinate on a session

This page explains how `hrafnar message` and `hrafnar interrupt` act on one
session without two turns running beside each other, and without a turn
running beside anything an earlier one left unconfirmed. The answer spans
`app::message`, `interrupt_cmd`, `claims`, `inflight`, `sessions::query`,
`sessions::handoff`, `launches` and `harness::invoke`, so it lives here; each
piece's own rule is on its code.

## The files a session has on disk

A session's state is spread over these stores, each written by a different
party:

- **Session row**: the sidecar log (`sessions`), appended by the run task as
  soon as a run ends and before its result is printed. It names the session's
  project, audit id, harness and inherited settings, and its epoch drives the
  stale-cache gate. A session with no row cannot be continued.
- **Claim**: `fences/SESSION/LAUNCH.claim` (`claims`), the one gate. The
  launch (one `hrafnar` process) that may advance a session writes it first:
  before `go` of any resume, and before the first row of an id a fresh run
  produced. It stays `held` for the launch's whole life and is lifted only
  when that launch has positive evidence that everything it started is over
  and recorded; otherwise it becomes `blocked` with the reason. A claim whose
  owner is gone, a blocked one, an unknown file and unreadable state all
  refuse until the operator removes them. Nothing ever reclaims one. The
  claim state `blocked` is the file's word only; outside `claims` the code
  calls it a kept claim (`claims_kept`), since `blocked` there is the
  provider's auth or quota verdict.
- **In-flight marker**: one file per invocation (`inflight::Guard`), written
  before the harness spawns whenever the session id is known. It names the
  owning `hrafnar`, its launch, the keeper pid once there is one, the run id,
  and its phase: `Running`, then `HandoffPending` once the harness has exited
  and the run is recovering and recording. Markers say what runs and whom to
  interrupt; they gate nothing, and readers reclaim one once its owner and
  keeper are gone.
- **Readiness**: the marker's `signal_ready` flag, set once the harness has
  printed output. Before that, codex's node wrapper can die on `SIGINT`, and
  agy can die silently on one, so nothing signals it. Readiness is per
  harness process: an invocation that runs several (agy continuing past a
  permission denial) withdraws it when a process is reaped and before the
  next keeper is named, so the gap between processes reads as not yet
  signalable.
- **Interrupt request**: an empty file named for the session and the exact
  run id, written by the interrupter before the signal. The owning run
  consumes it once the harness has been reaped, which is how it tells an
  interrupt from a mid-turn death: the exit status is the same.
- **Handoff receipt**: `<run id>.result` (`sessions::handoff`), published by
  the owning run after every recovery and recording attempt. It says whether
  the targeted turn was interrupted, which run and session settled the
  handoff, whether a session row was written or deliberately skipped with
  a successful audit, and whether a provider refusal barred delivery. A
  marker whose run has a receipt is no longer a steering target, whatever
  is left of it on disk.

The **launch lock** is `<session>.launch` beside the marker. It is held only
for one short admission transaction, never across a wait. Its holder unlinks
it on release, still holding it, and an acquirer that finds the path no
longer names the inode it locked retries.

## Why the claim is raised first

A guard written only once something went wrong is a write that can itself
fail, and then nothing guards the session; and markers, which a later reader
reclaims, cannot carry it. So the claim stands before the work, and every
failure is on the safe side: a claim that cannot be written refuses the
launch, a release that cannot be written leaves the session refused, and a
launch that dies without deciding leaves a claim whose owner is gone.

The verdict a launch releases on (`launches::Launch::release_claims`) is
launch-wide and needs all of:

- every keeper any of its invocations admitted reported a clean teardown, or
  never got `go` (`contained::Evidence`)
- every command its harnesses relayed was reaped, and every launch those
  commands made is sealed with a certified subtree, or ran no attempt
  (`launches::children_settled`)
- every row and receipt it owed was written

It is decided once, after the last receipt and the broker's shutdown, and
before the result is printed, so the continuation command printed with an
interrupted run is never one that would be refused.

## What a message does

`hrafnar message <ID>` runs these steps in order:

1. Reads stdin, so a missing message never costs the turn in flight.
2. Captures the live markers and the rows, and validates the target project
   from the row, or the marker of a fresh run that has no row yet, before
   signalling anything.
3. Steers until the run in flight has taken the message, or it holds the
   claim. Each step is one transaction under the launch lock, which observes
   markers and claims afresh and then does exactly one thing:
   - a run in flight or being recorded: release the lock; for a run in
     flight, leave the message for that exact run (see "Handing a message to
     the run in flight"); then interrupt it or wait for its receipt (see the
     next section). A message acts on at most one run; a different run seen
     afterwards refuses, except the recovery of the one it acted on, which it
     only waits for.
   - another live launch holding the claim with no run: release the lock and
     wait, bounded by `timings::CLAIM_WAIT`.
   - a claim that will never lift: refuse with its reason and file.
   - no claim: write its own and go on; with `--no-continue`, refuse
     instead, so the sender never continues the session.
   Before any wait, a run or claim of a command this message runs inside of
   refuses (`broker::RelayContext`), and every wait ends when the command is
   told to stop.
4. Rereads the rows, validates the project again and requires it to match
   step 2, applies the stale-cache gate and inherits the settings from the
   latest row.
5. Takes the host launch lock, a wait a stop ends too, and invokes the
   harness, releasing the lock the moment the harness spawns.

A second message that arrives while the first holds the claim waits for the
first's marker, then interrupts it. A grok turn in flight is refused,
because grok has no interrupt lever. A marker whose owner is gone while its
keeper still tears down refuses the message.

## Handing a message to the run in flight

The run a message interrupts continues the session itself, so the turn runs
in that run's environment under the claim it already holds, its caller gets
the answer, and the sender does not wait for the turn.

Every mailbox step below runs under the session's launch lock, so no two of
them interleave.

- The sender publishes only to a run whose marker declares the mailbox
  protocol (`inflight::MAILBOX`), and only while it still observes that exact
  run `Running` under the lock. It writes the message under a name of its
  own and hard-links it into place as `SESSION.RUN.mailbox` beside the run's
  interrupt request, keeping its own link, before the request and the
  signal. A sender outside the protocol links `SESSION.RUN.message` instead,
  by name and unlocked, which no owner of the protocol takes, so it cannot
  disturb this slot. The link fails when a message for that run is already
  waiting; the sender then waits for it to be taken and hands its own to the
  turn that one starts.
- The owner, after each turn ends and before it publishes that turn's
  receipt, takes the message at most once per run: it reads it whole, then
  renames it to `SESSION.RUN.accepted` (`inflight::take_message`), unless a
  resume could not follow safely. A read or rename that fails takes nothing.
  It then records the ended turn and resumes the session with the message,
  naming the ended run as the new marker's `predecessor`.
- Once the receipt is out, or when the sender is stopped or fails after
  publishing, it settles the message by inode (`inflight::Submission`): its
  own link still in the slot means not taken, and it removes it; its own
  link as the acceptance means taken. A message another sender linked into
  the slot after the owner took this one is that sender's, not this one's,
  and each finds its own answer. Neither answer means the owner is outside
  the protocol or a read failed, and the sender reports it may have been
  taken rather than continue the session.
- Not taken: the sender goes on to claim the session and continue it
  itself, or with `--no-continue` stops there. Taken: the sender exits.
- A sender that dies or is forced to exit before settling leaves its files
  behind. Its own link names its process, and a marker sweep removes the
  files nobody can read again (`inflight::reclaim_mailboxes`); a slot whose
  run is still marked is left for that run to take.

A Claude tool can reserve finish for its own invocation through the broker.
The invocation lock serializes that reservation, message-driven interrupt
commitment, and the take. Finish publishes launch closure while holding the
lock. Even a sender that passed the last closure check settles its submission
without signalling if finish won. The PostToolBatch hook reads the reservation
and asks Claude to stop after the batch. The exact invocation's reservation
and Claude's successful hook stop together establish a self-finished outcome.

Most reasons an owner declines show only when the turn ends: leftovers, an
id it could not bind (bound after the turn returns), a cold cache. The cap
and an owner stop are certain earlier and monotonic for the launch. There
is one process and one owner loop per launch: it has taken its last allowed
message, or its lifecycle was told to stop. The owner then publishes
`launches/ids/LAUNCH.closed` (`launches::Closure`): for the cap before the
turn that carries the last message starts, for a stop from a task watching
the exact lifecycle `take_message` reads. The sender reads the closure of
the run's launch when it observes the run, again under the session lock
before publishing, and once more after publishing and before the interrupt;
on that last look it settles its message instead of interrupting, and an
acceptance still wins. A closed launch with `--no-continue` or `--launch`
refuses with nothing interrupted. For a cap or stop, a plain sender
interrupts without publishing and continues the session itself. A finish
reservation also prevents a plain sender from signalling that invocation.
A closure that cannot be read refuses. A stop whose closure lands after
that last look
is learned after the turn, as an ordinary decline: the interrupt it sent is
real, so the answer is the run's, as below. An owner older than the closure
never writes one, and is only learned about after the turn.

A run already recording is only waited for. Waiting signals nothing, so it
does not use up the one turn a message acts on, and a turn that run's owner
starts next is handed the message like any other.

## A message addressed to a launch

`hrafnar message --launch L` (`app::message_launch`) uses the same mailbox,
interrupt and settlement, but its destination is the launch, not a session:
a session can pass to another launch once L's claim lifts, and L can move to
another session (a claude token retry starts a fresh one). So every step
routes afresh from L's receipt, seal and owner and from the markers naming L,
with the predecessor rule applied per session, and only then takes that
session's lock. Session evidence never ends the send: another launch holding
the session, nothing holding it, a contended lock or a handoff waited for all
route again. Only L sealed, its owner gone or L closed to messages answers
"never" (exit 4); no run of L observed, or no receipt of L yet, answers "not
yet" (exit 6). The seal, owner and closure are read again under the session
lock, last before publishing, because that lock does not hold off L's end.
Once the message is published and the run interrupted, the answer is that
run's, as with `--no-continue`.

## What an interrupt does

`interrupt_cmd::interrupt_observed` acts on one observed run id, never on
whatever is in flight later:

1. A run that is, or recovers, a run this command runs inside of refuses.
2. If the marker is `HandoffPending`, the harness has already exited, so it
   only waits for the receipt.
3. Otherwise it waits up to `timings::INTERRUPT_PID_WAIT` for `signal_ready`,
   counted afresh for each keeper the marker names and waived while that
   keeper is gone (the gap between two processes of one invocation). If the
   receipt appears meanwhile, the run ended and there is nothing to
   interrupt.
4. It reobserves the marker, pins the keeper by pidfd and checks it belongs
   to the marker's owner. A changed run id or owner means wait for the
   original run's receipt instead. The same run no longer ready, or a keeper
   gone by the time it is pinned, means its process ended: back to step 3
   for the next one. A live keeper that cannot be pinned means wait for the
   receipt.
5. It writes the interrupt request, then sends `SIGINT` to the keeper, which
   forwards one `SIGINT` to the harness. An agy run checks for the request
   before it starts another process and ends interrupted instead. While the
   request is unconsumed and the receipt not out, a further ready keeper of
   the same run is signalled too, so while the interrupter waits a request
   that missed its process does not sit unread under a running turn. One
   cancelled in between, or whose wait for the next process's readiness
   times out, leaves the request to that process's settlement:
   that process runs its turn and, without an answer, ends interrupted.
6. It waits for the receipt. If the owner dies without one, it reads once more
   before reporting the handoff missing, because publication can race the
   liveness check.

`hrafnar interrupt` then waits, bounded, for the run's launch to decide its
claim, and prints the continuation command, or why the session cannot be
continued. A claim of any other launch is a later turn, not this run's
verdict.

## Recovery and the receipt

A codex run that dies mid-turn is resumed once automatically under the same
owner and the same claim. The replacement's marker names the first run as its
`predecessor`, and `sessions::query` resolves the two markers to the
replacement. An interrupter already holding the first run id keeps waiting
on that run's receipt, which the owner publishes after the replacement ends.
Any other pair of live markers for one session reads as ambiguous, and both
verbs ask you to retry.

An interrupted run is flagged `interrupted`, is never auto-resumed or bundled
as an incident, and counts as failed for the exit status unless it has an
answer. A request beside an answer normally does not count, because the
harness can finish between the request and the signal. The exception is a
claude turn whose Stop hooks the signal cut short (`Outcome::cut_short`): the
keeper delivered the SIGINT and claude's result shows the cut, so the run is
both answered and interrupted. Its receipt says so (`Handoff::answered`), and
an owner that takes a message after any answered turn names that turn's run in
the next one's result, which is all its caller is given.

## Fresh ids

A fresh codex or agy run learns its id from its own first event, and a fresh
grok run may report one grok assigned; all are new sessions. Such an id is
bound to its launch (`launches::Launch::bind_fresh`) before its first reuse,
an auto-resume, a grok wake or an agy continuation, or its first row,
whichever comes first: it must have no row yet and be claimable. One that
is not is never recorded or resumed by that launch, so nothing can
continue it.

## Stated consequences

- A nested launch that does not finish within the settle budget after its
  parent's turn ends, or is forced to exit, leaves the parent's session
  refused until the operator checks it.
- A launch whose verdict is negative keeps every claim it holds, including
  that of a session it touched cleanly.
- Two sessions that steer each other from inside their turns at once both get
  interrupted, and both commands refuse or are stopped; nothing is left
  refused by a command that ran no attempt. A relayed message stopped this
  way says it was not sent and names mutual steering as the likely cause,
  rather than resolving it.
