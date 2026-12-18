# Why a run failed

How to tell why a run produced no usable answer, and what to do next.

## Exit status and the digest

A failed run exits `1`, or `3` when something it started was left running
(see "Processes left running"). `hrafnar man run` lists every status.

Most failures still print a session ID and a digest, because the session
exists and you can inspect it or message it. Read the digest top down:

- **`turn failed: reason`**: the harness stated why it ended the turn. See
  "A stated failure".
- **`stopped: kind (word)`**: the turn ended without an answer for a reason
  the harness gave in a field, as one of `turn_limit`, `output_limit`,
  `context_limit`, `cancelled` or `other`, followed by the harness's own
  word. See "A turn that stopped".
- **`hrafnar failed: reason`**: `hrafnar` could not verify the result. See "A
  result hrafnar could not verify". It fails the run even when an answer was
  captured, and `hrafnar` never retries it.
- **`terminated by hrafnar: reason`**: `hrafnar` ended the process, for an
  interrupt, a signal or the codex stall watchdog. This isn't always a
  failure: the watchdog also ends a codex process that wrote its answer and
  then hung, and that answer is kept.
- **`last retry notice: ...`**: codex was retrying a request (a model at
  capacity, a rate limit, a dropped connection) and the run ended without an
  answer. See "A stall". A retry notice is never a `turn failed`.
- **`recovered`**: codex never reported its answer but wrote one to its
  transcript, and `hrafnar` restored it. This is a success even though
  `captured` reads `false`.
- **`captured: false` with none of the above**: the run died mid-turn
  without saying why. See "A death".
- **`captured: true`**: there is an answer. A non-zero process exit after it
  is reported but doesn't fail the run. When the exit status is unknown and
  no signal was seen, a note says the answer was captured but the exit status
  could not be confirmed.
- **`permission denied: N tool calls: ...`**: the harness's permission
  gate refused that many tool calls, the first few named with the command,
  path or action each was refused for. On claude and maki this doesn't fail
  the run: an answer beside it is kept, but it was reached without those
  calls, so check whether it depended on them. Agy ends the turn at a
  refusal, so `hrafnar` continues the session, telling the model what was
  refused, up to five times, and says how often; then the run fails.
  A refused call the run needed means too narrow permissions
  (`hrafnar man sandbox`). For maki the number is a lower bound
  (`hrafnar man denials`).

`hrafnar sessions ID` shows the same digest later (see
`hrafnar man sessions`).

## A stated failure

A stated failure means the harness refused or could not run the request: the
content was flagged, a rate limit or quota ran out, authentication failed, or
the model name is unknown. The reason comes first in the digest, because the
next move follows from it.

`hrafnar` never retries a stated failure, since resending the same request
gets the same refusal. Fix the cause (model name, credentials, quota or
prompt) and start a fresh run. If the cause was transient, message the
session instead.

## A turn that stopped

A `stopped` line means the harness said in a field why the turn ended before
an answer, so you can branch on it without matching harness wording. The text
printed is whatever the turn had produced, never an answer, and the run exits
`1`. The line comes beside `turn failed`, which keeps the harness's account.

- **`turn_limit`**: the harness's cap on turns or agent steps. The work so
  far is in the session: message it to continue, or narrow the task.
- **`output_limit`**: one response hit the model's output cap. Message the
  session asking for the rest, or for a shorter answer.
- **`context_limit`**: the conversation no longer fits. Start a fresh run
  with restated context.
- **`cancelled`**: the harness cancelled the turn. A cancellation `hrafnar`
  made itself, by an interrupt, shows as interrupted instead.
- **`other`**: a stop with no shared meaning, such as maki's `compact` or
  `dropped`. The word after it says which.

A turn counts as answered only when the harness says it finished. A maki or
claude turn that stopped at a limit is not an answer, even when the harness
doesn't flag it as an error.

## A death

A death is a turn cut off with no final answer and no reason given. Only
codex runs get a second chance, in two steps:

1. If codex wrote a final answer to its transcript but exited before
   reporting it, `hrafnar` restores the answer and the digest says
   `recovered`.
2. If there was no answer, `hrafnar` files an incident bundle (see
   `hrafnar man sessions`) and resumes the session once with a nudge to
   finish (see `hrafnar man run`).

`hrafnar` doesn't resume a codex death that was interrupted, or one that left
processes running.

Claude, grok, maki and agy classify their own turns, so `hrafnar` never
resumes a death of theirs. A turn of theirs that ends without an answer
is reported with the reason the harness gave. A run of theirs killed or
crashed after it started is a death, and keeps its session ID. An agy model
or API failure is a stated failure whose reason quotes agy's `AGY_ERROR`
line.

A run that never started has no session. A grok turn that died before any
usage was counted also shows none if grok's event log can't be read. Maki
saves a session only once it holds a message, so a maki killed while still
connecting to its model vendor can leave an ID maki reports as not found.

## A stall

A stall is a codex run that makes no progress, with no final answer, for
`stall_timeout_secs` (set in `[_defaults]`; `0` turns the check off).
`hrafnar` stops it as stalled. Progress is codex writing something new to its
transcript, or reporting on its output that a turn or item started, changed
or ended. Codex normally does one or the other every few minutes, even while
it waits on a long command, so `hrafnar` treats a long gap as a run getting
nowhere. That rule is empirical: a change in how often codex reports could
make it misfire, and a command that outlasts the timeout without codex
checking on it is stopped too.

Codex retrying a request isn't progress. When the model is at capacity, a
rate limit is hit or the connection drops, codex retries for as long as the
server keeps saying to wait, so a run stuck retrying is stopped like any
other stall. The check doesn't need the transcript: a run whose transcript
can't be found or read is bounded by its output alone.

A stalled run's digest says `terminated by hrafnar`, with how long the run
went without progress and the transcript's last event. When codex had
printed a retry notice, `last retry notice:` gives the latest one and how long
before the end it arrived. The run may then have been waiting on the model, so
for a model at capacity try another harness of the profile (`--harness`), or
message the session later. Codex can recover
after a notice, so it is evidence, not the cause.

After a stall the output ends with the command to continue the session, and
the suggestion to rerun on another of the profile's harnesses when the model
was at capacity.

`hrafnar` files an incident bundle and treats the stall as a death, so it
resumes the session once as "A death" describes. A run stuck retrying is
therefore stopped twice, each attempt after the timeout without progress,
before its caller hears back; the reported result then says the resume also
ended without an answer.

## An interrupt

An interrupt is a turn ended by `hrafnar interrupt`, by `hrafnar message` on a
running turn, by a signal to `hrafnar` or by its deadline
(`hrafnar man deadline`). The digest is flagged interrupted.
The first two exit `1`. `hrafnar` never resumes an interrupted run or files an
incident for it. If the harness finished before the interrupt arrived, the
answer stands and the run succeeds.

## A result hrafnar could not verify

A `hrafnar failed:` line means `hrafnar` needed a fact to accept the result
and couldn't get it:

- a claude or maki run whose last result can't be read or classified, or that
  went on after it without another
- a claude run that ended before reading its background work's outcome
- a grok turn with no stop reason, or an unrecognised result object
- an agy result with no status, an unknown status or finish reason, no
  response text beside a success, or more than one result for the prompt;
  an agy process that exited cleanly with no result; or agy lines naming a
  conversation other than the session's; agy not continued
- grok background work `hrafnar` could not check, a wake turn that could not
  launch, or the wake limit (see "A finished run with no report")

Each of these fails the run. Rerun it, or message the session to finish.

## A finished run with no report

Grok can end its turn while one of its commands is still running in the
background, and then never see the result. `hrafnar` waits for that work and
resumes the session with the shell results it finds, printing each wake. It
repeats until a turn ends with nothing unread.

`hrafnar` can't read a finished grok subagent's result, so that subagent's
wake only tells the model to fetch it. A clean wake turn doesn't prove the
model read it. One gap is known: a background subagent that finishes while
the turn is still running can go undetected.

The run fails with `hrafnar failed:` when either of these happens:

- grok still has unread results after ten wakes
- grok's own record of the session can't be read or parsed

`hrafnar` doesn't wake grok after a turn without an answer. When a wake turn
fails under way, its failure is the run's, with the earlier text below it,
marked `(written before that wake-up)`.

For shell command timeouts and when grok moves a command to the background,
see `hrafnar man limits`.

## Processes left running

When a run ends, however it ended, `hrafnar` ends whatever the run's agent
started that is still running: background commands, daemons, and shells in
sessions of their own. That includes daemons the next run starts again when
it needs them, such as a build cache server. `hrafnar` records this in the
session record (`leftovers`) and doesn't print it.

What `hrafnar` could not end is printed above the `runtime:` line, and the
command exits `3`. The lines are:

- **`left running: N processes ... started survived teardown`**, then one
  line per process with its pid and command line. `at least N` means more
  may remain that could not be identified.
- **`teardown outcome unknown: ... (keeper pid N): reason`**: `hrafnar`
  could not confirm the teardown, so processes the run started may still be
  running. Any it knew to have survived are listed under it.

Either way, the run's processes may still be changing the tree. Check them
before you start more work there.

When `hrafnar` is signalled, it prints the same report to stderr before it
exits. When `hrafnar` is killed outright, what its run started is still torn
down, but nothing is printed. The outcome is appended, best effort, to
`teardowns.jsonl` (or `teardowns-private.jsonl`) beside the session logs.

## Before anything launched

These errors fail the run before any session exists, and nothing is sent:

- no prompt on stdin
- a config file that doesn't parse
- an unknown archetype
- no profile given and no `[_defaults].profile` set, or an unknown profile
- a profile with no entry for the harness `--harness` names
- a chosen harness that isn't installed on this host, or whose version
  `hrafnar` doesn't support (`hrafnar man versions`)
- a project that `-C` can't resolve

The error says which one, and what to change.

## A run that cannot write

A run that should have edited files but couldn't is a sandbox question: see
`hrafnar man sandbox`. A grok write run cancelled at its first edit, with a
hint about folder trust in the reason, ran in a folder grok doesn't trust.
