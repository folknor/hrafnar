# Why a run failed

How to tell why a run produced no usable answer, and what to do next.

## Exit status and the digest

A failed run exits `1`; `8` or `9` when the provider refused it, on sign-in
or on limits; or `3` when something it started was left running (see
"Processes left running"). `hrafnar man run` lists every status.

Most failures still print a session ID and a digest, because the session
exists and you can inspect it or message it. The digest opens with the
harness's exit status, then whether it reported a final answer, then the
reason. What its lines say:

- **`harness exit: N`** and **`harness signal: NAME`**: how the harness's own
  process ended, `-` when unknown. This is never `hrafnar`'s exit status: the
  numbers overlap (agy exits `3` on a model or API failure, where `hrafnar`'s
  `3` means something was left running), and a non-zero one beside a captured
  answer doesn't fail the run.
- **`blocked: auth`** or **`blocked: quota`**: the harness refused sign-in
  or usage. Its text follows, and any model text is labelled interim.
  The same digest appears when no turn was established.
- **`resets:`**: for quota, a UTC time marked exact or estimated, or
  `unknown` when the harness supplied no reliable reset.
- **`next:`**: what to check or do after the refusal. Sign-in advice
  follows the harness's evidence. For quota, use another harness, or
  wait for the reported reset. With an unknown reset, check the plan
  or spend limits. If the attempt may have acted, inspect its effects
  before replaying. Wait for teardown when it cannot be confirmed.
  Over `-H`, the local caller may report unconfirmed settlement after
  the remote output has already arrived.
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
  interrupt, a signal, an agy quota refusal or a stall watchdog.
  The codex watchdog also ends a process that wrote its answer and then
  hung, and that answer is kept.
- **`last retry notice: ...`**: codex was retrying a request (a model at
  capacity, a rate limit, a dropped connection) and the run ended without an
  answer. See "A stall". A retry notice is never a `turn failed`.
- **`recovered`**: codex never reported its answer but wrote one to its
  transcript, and `hrafnar` restored it. This is a success even though
  `captured` reads `false`.
- **`captured: false` with none of the above**: the run died mid-turn
  without saying why. See "A death".
- **`stderr:`**, last, its lines indented: the harness's stderr,
  for a process that exited before starting a turn and for a turn that
  died with nothing else saying why, a stall included. It is the harness's
  only account of how it ended. A long one keeps its beginning and its end
  with `...` between, so a crash trace after many warnings survives. The
  answer text never repeats it.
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
the model name is unknown. The reason comes right after `captured`, ahead of
every other outcome line, because the next move follows from it.

`hrafnar` never retries a stated failure, since resending the same request
gets the same refusal. Fix the cause (model name, credentials, quota or
prompt) and start a fresh run. If the cause was transient, message the
session instead.

## A turn that stopped

A `stopped` line means the harness said in a field why the turn ended before
an answer, so you can branch on it without matching harness wording. The text
printed is whatever the turn had produced, never an answer, and the run exits
`1`. A stop is never called a death. When the harness also gave an account,
a `turn failed` line keeps it beside the stop.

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
line. With agy 1.6.1, hrafnar also ends a quiet turn as `blocked: quota`
when agy records an individual quota refusal for that conversation and
leaves the turn open. This can stop work the run started, including
subagents. Check for effects before replaying the prompt.

A run that never started has no session. A grok turn that died before any
usage was counted also shows none if grok's event log can't be read. Maki
saves a session only once it holds a message, so a maki killed while still
connecting to its model vendor can leave an ID maki reports as not found.

## A stall

The codex watchdog ends a run after `stall_timeout_secs` without progress
or a final answer. The agy watchdog ends a run after eight minutes without
conversation progress while agy reports no active tool. An agy stall alone
carries no quota verdict. See `hrafnar man stall` for what counts as progress
and what happens next.

## An interrupt

An interrupt is a turn ended by `hrafnar interrupt`, by `hrafnar message` on a
running turn, by a signal to `hrafnar` or by its deadline
(`hrafnar man deadline`). The digest is flagged interrupted.
With no answer to keep, the first two exit `1`. `hrafnar` never resumes an
interrupted run or files an incident for it. If the harness finished before
the interrupt arrived, the answer stands and the run succeeds.

Claude runs its Stop hooks after its last reply and before it ends the turn.
Any of these landing there cuts the hooks short. If claude then closes the
turn as finished, the reply is kept and the run succeeds: the digest has
`captured: true`, `terminated by hrafnar` and a note. A hook allowed to
finish could have sent claude back to work. The reply is not kept when claude
is killed first or had not read the outcome of background work; look in
`hrafnar transcript` then. Hooks cut short by anything but `hrafnar` fail
the run as unverified, with the reply printed.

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

A run whose agent started processes `hrafnar` could not end, or whose
teardown it could not confirm, prints them above the `runtime:` line and
exits `3`. Those processes may still be changing the tree: check them
before you start more work there. The lines are in
`hrafnar man left-running`.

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
