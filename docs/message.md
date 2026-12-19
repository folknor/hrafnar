# Steering a session

This page covers how you send a follow-up to a session, interrupt its turn,
and continue it later with `hrafnar message` and `hrafnar interrupt`.

## Sending a message

You pipe the message into `hrafnar message` with the session ID. The ID is
the one printed as `session: ID` above a run's response:

```sh
echo "Also check the error paths." | hrafnar message 1234abcd
```

What happens depends on the state of the session:

- **Idle session**: the message continues it as a new turn.
- **Codex, claude, maki or agy turn in flight**: `hrafnar` interrupts that
  turn, which cuts it off and loses whatever it hadn't finished, and hands
  the message to the `hrafnar` running it. That `hrafnar` continues the
  session with the message, in its own environment, and its caller gets the
  answer to the message as the run's result, labelled as such, with the
  exit status of that turn. `hrafnar message` prints `delivered:` and exits
  0 as soon as the message is taken; it doesn't wait for the turn. If the
  turn finishes
  before the interrupt takes effect, its answer is in `hrafnar sessions` and
  the message still continues the session in the same run.
- **A turn in flight whose run can't take the message**: when the run is
  stopping, something its turn started survived teardown, or it has already
  taken as many messages as one run takes, `hrafnar message` continues the
  session itself once the run has ended, as for an idle session.
- **Grok turn in flight**: refused. Grok has no way to stop a turn from
  outside. Send the message once the turn ends.
- **A run already recording its result**: `hrafnar message` waits for it,
  then goes on as for whatever it finds next: the turn that run starts, if it
  starts one, or an idle session.

If the message's fate can't be told, because the run in flight may have taken
it, `hrafnar message` says so and exits 1 rather than send it again. Check
`hrafnar sessions ID` before you resend.

### Only to a run in flight

`--no-continue` never continues the session from `hrafnar message`
itself, and `--launch LAUNCH` addresses the message to a launch rather than
a session: only a run of that launch takes it. Both, their `not delivered:`
and `not yet:` answers and their exit statuses are in `hrafnar man deliver`.

A session ID you message must be 1 to 128 ASCII letters, digits, `-` or `_`.
Recorded sessions with other IDs stay readable in `hrafnar sessions` but can't
be messaged. The `launch: ID` line a run prints first is not a session ID: a
message to it is refused, naming the session that launch recorded, or
pointing at `hrafnar sessions --launch ID` when it can't tell which.

`hrafnar message --dry-run` checks the session and project, prints the message
and sends nothing.

A message is a launch, like a run: `--launch-id ID` names it, and
`hrafnar sessions --launch ID` shows what it did, including the turn it
interrupted (`hrafnar man launches`).

## Interrupting without a message

`hrafnar interrupt ID` ends a codex, claude, maki or agy turn without
sending anything. An agy run that is continuing its session past a
permission denial (`hrafnar man failures`) is interrupted in whichever of
those turns it is on, or the next one once it starts if caught between
them. It waits for the run to record its session and for its `hrafnar` to
confirm everything the run started is over, then prints the
`hrafnar message` command that continues it, or why the session can't be
continued yet. A run that is already recording its result gets no signal;
`hrafnar interrupt` waits for that handoff instead. The interrupted run exits
1, like any run that produced no answer.

Neither command can steer a turn it is itself running inside of: a session
can't message or interrupt its own turn, or a turn of a session that started
it, since that turn can't end before the command does. Both refuse instead.

If the run in flight was started by a `hrafnar` build that can't hand off its
result, both commands refuse before signalling it. Wait for that run to
finish.

## Never kill hrafnar to stop an agent

Interrupt a turn with `hrafnar message` or `hrafnar interrupt`, never by
stopping or killing the `hrafnar` process. A signal to the process works in
stages:

1. The first SIGINT, SIGTERM or SIGHUP (a closed terminal; ignored under
   `nohup`) ends its codex, claude, maki and agy turns
   the way `hrafnar interrupt` does, records them within a bounded wait,
   tears down what is left, and then lets the command finish and print its
   result.
2. A further signal exits without waiting. The sessions it was running stay
   refused until you check them, as under "Which sessions can be messaged".
   A `hrafnar message` forced to exit before it reports its outcome says
   nothing about its message: the run in flight may already have taken it,
   or may still take it. Check `hrafnar sessions ID` before sending it again.

Neither stage waits for a stderr that nobody reads: what it can't take within
a moment is lost.

SIGKILL loses the record and leaves the sessions refused, though what the
runs started is still torn down. Grok turns aren't ended gracefully at any
stage. A session without a record can't be continued at all.

## What a message inherits

`hrafnar message` sends stdin as-is: no archetype prime and no profile, so it
takes no `-a`, `-p` or `--harness`. The session keeps the settings recorded
for it, and `hrafnar` announces most of them as it starts:

- the harness
- the sandbox level, for example
  `sandbox: workspace-write (inherited from the session record)`
- the model and effort
- the writable roots, as `hrafnar man sandbox` describes
- for codex and grok, the `CODEX_HOME` or `GROK_HOME` it was stored under
- for claude, the `claude_token_command` credential, when the session was
  created with one
- for claude, the profile's `prompt_cache_ttl`, over any value in the
  message's own environment
- for claude and codex, the profile's `context_window`, over any value in
  the message's own environment
- for claude, the `claudemd` files, by the paths the session recorded,
  read again for each message (`hrafnar man instructions`)

A maki session records no effort. Maki resumes at the thinking level its own
config sets, else the one it last used anywhere on the host, not necessarily
the one the session ran at. An agy session records no effort either: agy's
effort is part of the model, which the session keeps.

The session record has env names but no values, and no codex `config`
overrides. So a follow-up runs without the profile's `env` and `config`
entries, apart from the home above. A session that relied on one, such as a
custom endpoint, loses it.

A message taken by the run in flight runs in that run's environment. A
message `hrafnar message` continues itself gets the environment of the
`hrafnar message` that sends it, built as `hrafnar man run` describes, not
the environment the session was started with. To give that turn the same
variables, send the message from an environment that has them. That doesn't
work for `CLAUDE_CODE_OAUTH_TOKEN`, which only claude gets from there
(`hrafnar man claude-token`). A message sent from inside a session is
relayed, and runs with the environment of the `hrafnar` that launched that
session.

## Where a message runs

A message runs in the project the session was started in, whatever your
current directory. With `-C`, the selected project must be that one. Before it
interrupts anything, `hrafnar` checks that:

- the project directory still exists
- its `.hrafnar.toml` parses
- its audit id is the one the session was recorded under
- the session's harness is on `PATH` and its launch isn't vetoed, such as
  claude with `CLAUDE_CONFIG_DIR` set or a `HOME` that is not UTF-8
- the harness's version is supported (`hrafnar man versions`)
- a codex or grok home that is not UTF-8 can still be selected
- a codex session isn't archived: `codex unarchive` it first
- a claude or agy session is one of the `HOME` you send with
- for a claude session created with a `claude_token_command` token, the
  command gives a token (`hrafnar man claude-token`)

If any check fails, nothing is interrupted and nothing is sent.

## Which sessions can be messaged

You can message a session this host's `hrafnar` recorded, or a fresh run
still in flight here, whose record the message waits for after the interrupt.
An ID with neither is refused; `hrafnar sessions` lists what this host knows.
So is a session with a row that can't be read (`hrafnar man session-log`),
unless the message is only to be handed to a run in flight.

A session whose earlier `hrafnar` died while its processes were still being
torn down shows as `[cleanup pending]` in `hrafnar sessions`. `hrafnar`
refuses messages and interrupts to it until the teardown ends.

Every `hrafnar` that may advance a session holds it from before its turn
starts until it has confirmed that everything the turn started is over and
recorded. While it holds the session, a message waits for it, up to a few
minutes. A session stays refused when that confirmation never came:

- something its last turn started survived teardown, or its teardown could
  not be confirmed
- its last turn ran `hrafnar` commands (see `hrafnar man run`) that weren't
  confirmed finished
- its session record or handoff could not be written
- the `hrafnar` running the turn failed internally (a panic), or was killed
  before it could confirm anything

The refusal says which, and names a file: check that nothing the session's
runs started is still running in the project, remove the file, and send the
message again.

## Cold sessions

When `hrafnar message` starts the next turn itself, it refuses a session idle
past its harness's continuation limit, unless you pass `--cold`. The limits,
what "idle" counts from and what `--cold` costs are in `hrafnar man cold`.

## Several messages at once

`hrafnar` admits one message to a session at a time. A second message sent
while the first is waiting to be taken by the run in flight waits until it
has been, then hands itself to the turn the first one started, the same way.
A second message sent while the first continues an idle session itself
waits until the first has launched, then finds the first one's turn in
flight:

- on codex, claude, maki or agy it interrupts that turn
- on grok it is refused
- if the first turn has already finished, it continues the session once the
  first message is done with it

A message interrupts at most one turn. If yet another turn starts on the
session while it waits, it is refused rather than interrupting that one too;
retry it.

While a message holds a session it hasn't launched on yet, for instance
behind the host-wide launch lock, `hrafnar sessions` shows it as `[queued]`.
A message that arrives after the first launched but before the harness has
reported its process waits briefly rather than failing.

## Exit status

`hrafnar message` exits with one of these codes:

- **0**: the turn produced an answer, the run in flight took the message, or
  the command was a `--dry-run`
- **1**: the turn produced no answer, including an interrupted turn, or
  `hrafnar` failed to verify it, or its answer could not be written to
  stdout (`hrafnar man run`); also any refusal not listed below, and a
  message whose fate can't be told
- **3**: something the turn started was left running; this outranks 1
- **4**: with `--no-continue` or `--launch`, no run took the message,
  nothing was sent, and no turn was interrupted
- **5**: with `--no-continue` or `--launch`, the turn in flight was
  interrupted but its run didn't take the message, so the turn is lost and
  nothing was sent
- **6**: with `--launch`, the launch has no run to take the message now, or
  no launch of that id is recorded yet; nothing was sent
- **7**: its `--deadline-secs` passed first (`hrafnar man deadline`)

`hrafnar` never resumes an interrupted run on its own; `hrafnar man failures`
covers automatic retries.
