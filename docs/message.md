# Steering a session

This page covers how you send a follow-up to a session, interrupt its turn,
and continue it later with `hrafnar message` and `hrafnar interrupt`. The
commands come first, then what a message inherits, which sessions accept
one, and the exit status.

## Sending a message

You pipe the message into `hrafnar message` with the session ID. The ID is
the one printed as `session: ID` above a run's response:

```sh
echo "Also check the error paths." | hrafnar message 1234abcd
```

What happens depends on the state of the session:

- **Idle session**: the message continues it as a new turn.
- **Codex, claude or maki turn in flight**: `hrafnar` interrupts that turn,
  which cuts it off and loses whatever it hadn't finished, and hands the
  message to the `hrafnar` running it. That `hrafnar` continues the session
  with the message, in its own environment, and its caller gets the answer
  to the message as the run's result, labelled as such, with the exit status
  of that turn. `hrafnar message` prints `delivered:` and exits 0 as soon as
  the message is taken; it doesn't wait for the turn. If the turn finishes
  before the interrupt takes effect, its answer is in `hrafnar sessions` and
  the message still continues the session in the same run.
- **A turn in flight whose run can't take the message**: when the run is
  stopping, something its turn started survived teardown, or it has already
  taken as many messages as one run takes, `hrafnar message` continues the
  session itself once the run has ended, as for an idle session.
- **Grok turn in flight**: refused, because grok has no way to stop a turn
  from outside. Send the message once the turn ends.

A session ID you message must be 1 to 128 ASCII letters, digits, `-` or `_`.
Recorded sessions with other IDs stay readable in `hrafnar sessions` but can't
be messaged. The `launch: ID` line a run prints first is not a session ID: a
message to it is refused, naming the session that launch recorded, or
pointing at `hrafnar sessions --launch ID` when it can't tell which.

`hrafnar message --dry-run` checks the session and project, prints the message
and sends nothing.

A message is a launch, like a run: `--launch-id ID` names it, and
`hrafnar sessions --launch ID` shows what it did, including the turn it
interrupted (`hrafnar man tree`).

## Interrupting without a message

`hrafnar interrupt ID` ends a codex, claude or maki turn without sending
anything. It waits for the run to record its session and for its `hrafnar`
to confirm everything the run started is over, then prints the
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

1. The first SIGINT or SIGTERM ends its codex, claude and maki turns the way
   `hrafnar interrupt` does, records them within a bounded wait, tears down
   what is left, and then lets the command finish and print its result.
2. A further signal exits without waiting. The sessions it was running stay
   refused until you check them, as under "Which sessions can be messaged".

SIGKILL loses the record and leaves the sessions refused, though what the
runs started is still torn down. Grok turns aren't ended gracefully at any
stage. A session without a record can't be continued at all.

## What a message inherits

`hrafnar message` sends stdin as-is: no archetype prime and no profile, so it
takes no `-a`, `-p` or `--harness`. The session keeps the settings recorded
for it, and `hrafnar` announces each one as it starts:

- the harness
- the sandbox level, for example
  `sandbox: workspace-write (inherited from the session record)`
- the model and effort
- the writable roots, as `hrafnar man sandbox` describes
- for codex, the `CODEX_HOME` the session was stored under
- for claude, the `claude_token_command` credential, when the session was
  created with one
- for claude, the profile's `prompt_cache_ttl`, over any value in the
  message's own environment
- for claude and codex, the profile's `context_window`, over any value in
  the message's own environment

A maki session records no effort. Maki resumes at the thinking level its own
config sets, else the one it last used anywhere on the host, not necessarily
the one the session ran at.

The session record has env names but no values, and no codex `config`
overrides. So a follow-up runs without the profile's `env` and `config`
entries, apart from the `CODEX_HOME` above. A session that relied on one, such
as a custom endpoint, `GROK_HOME` or a model provider override, loses it.

A message taken by the run in flight runs in that run's environment. A
message `hrafnar message` continues itself gets the environment of the
`hrafnar message` that sends it, built as `hrafnar man run` describes, not
the environment the session was started with. To give that turn the same
variables, send the message from an environment that has them. A message
sent from inside a session is relayed, and runs with the environment of the
`hrafnar` that launched that session.

## Where a message runs

A message runs in the project the session was started in, whatever your
current directory. With `-C`, the selected project must be that one. Before it
interrupts anything, `hrafnar` checks that:

- the project directory still exists
- its `.hrafnar.toml` parses
- its audit id is the one the session was recorded under
- the session's harness is on `PATH` and its launch isn't vetoed, such as
  claude with `CLAUDE_CONFIG_DIR` set or a `HOME` that is not UTF-8
- for a codex session saved under a codex home that is not UTF-8, that home
  is codex's default, since `CODEX_HOME` cannot name it
- for a claude session created with a `claude_token_command` token, the
  command gives a token (`hrafnar man config`)

If any check fails, nothing is interrupted and nothing is sent.

## Which sessions can be messaged

You can message a session this host's `hrafnar` recorded, or a fresh run on
this host still in flight that hasn't recorded yet. The fresh run writes its
record when it returns, and the message waits for that record after the
interrupt. `hrafnar` reads the harness from the record. It refuses an ID with
neither a record nor a run in flight; `hrafnar sessions` lists what this host
knows.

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

A message pays off only while the harness's prompt cache is warm, so `hrafnar`
refuses a session idle too long:

| Harness | Refused when last touched more than |
|---|---|
| codex | 27 minutes ago |
| claude | 55 minutes ago |
| grok | 55 minutes ago |
| maki | 55 minutes ago |

These are continuation limits, sized to each harness's default cache
lifetime, not a promise that the cache is warm before them. A claude session
on a 5-minute `prompt_cache_ttl` is held to the same limit: past five
minutes its prefix may be written to the cache again, at the 5-minute rate,
and the message says so.

"Last touched" is the last time a turn showed the model answering: a
response, or a tool call the model made. That moment wrote the cache,
whether or not the turn went on to produce an answer. A turn that ended
before the model answered anything, a resume that died at startup say,
leaves the clock where it was, so it cannot make a cold session look warm.
`hrafnar sessions ID` shows the clock as `last model evidence`.

A session in which no turn ever showed the model answering is aged from when
it was opened, and the message warns that the cache warmth is unknown and the
session prefix may be reprocessed. That gives a first turn that died early
one window to be continued, never more. A record from before `hrafnar`
recorded this evidence counts from when its turn ended, and one with no usable
timestamp is never refused as cold.

The limit is checked when `hrafnar message` starts the next turn itself; a
message taken by a run in flight goes to that run's turn without it.

When `hrafnar` refuses a cold session, start a fresh run. Restate in its
instructions what the new session needs to know: the question, what has been
established, and what is left.

When reprocessing the session's history is still the cheaper option, as for a
long run cut short by a usage limit, an outage or a reboot, pass `--cold`. It
lifts the refusal for a session past its limit, and for one whose window
cannot be established, and no other refusal. Before sending, the message says
how long ago the session was last touched (or opened, or that its age is
unknown) and that its history is likely reprocessed at the uncached rate, or
on a 5-minute claude cache written to it again. `--cold` on a session within
its limit changes nothing.

## Several messages at once

`hrafnar` admits one message to a session at a time. A second message sent
while the first is waiting to be taken by the run in flight waits until it
has been, then hands itself to the turn the first one started, the same way.
A second message sent while the first continues an idle session itself
waits until the first has launched, then finds the first one's turn in
flight:

- on codex, claude or maki it interrupts that turn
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
  stdout (`hrafnar man run`)
- **3**: something the turn started was left running; this outranks 1

`hrafnar` never resumes an interrupted run on its own; `hrafnar man failures`
covers automatic retries.
