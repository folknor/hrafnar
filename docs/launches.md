# Launches

This page covers launches: how to name one, how `hrafnar` records which
agent sent it, and how to read a job back from it, as text or as JSON. How
nested runs are linked and the session and run views are in
`hrafnar man tree`.

## Naming a launch

A launch is one `hrafnar` run or message command, other than a dry run. It
is recorded from the moment it starts, before it waits for anything, and can
make more than one invocation (an automatic recovery, or a claude token
retry) or none: a refusal, or a message the turn in flight took. A command
from inside a session is a launch of its own, a child of the invocation
that ran it.

Name a launch with `--launch-id ID`: 1 to 128 letters, digits, `-` or `_`,
never used before on this host. A used id is refused before anything runs.
Without it, `hrafnar` picks one and prints `launch: ID` as the first line on
stderr. A command run from inside a session prints its output only when it
ends, so to know the id while it runs, pass your own. A dry run is not a
launch and refuses `--launch-id`.

## Who sent a launch

A Claude Code session and its Agent-tool subagents share one
`CLAUDE_CODE_SESSION_ID`, so a launch's `claude_code_session` cannot say
which of them ran it. Its `caller` can:

- `{"kind": "main", "session": ...}`: the session's main conversation, with
  its `agent_type` when the session runs as an agent (`claude --agent`)
- `{"kind": "agent", "session": ..., "agent_id": ..., "agent_type": ...}`: a
  subagent. `agent_id` names its stream in `hrafnar transcript SESSION
  --agents`
- `{"kind": "ambiguous", "session": ...}`: more than one Bash call named the
  launch's id, so which one ran it is not known
- absent or null: not known

The evidence comes from `hrafnar hook claude-pretooluse`, run by Claude Code
as a `PreToolUse` hook on Bash. It reads each command before it runs and
records the calling agent against every `--launch-id` the command gives a
`hrafnar` run or message; the launch takes it when it starts. It prints
nothing and never blocks a call. `hrafnar` puts it in place itself:

- a claude session `hrafnar` starts gets it on its command line, so a
  command one of its agents relays names that agent, in that session. A
  codex, grok, maki or agy session gets none
- a launch from a Claude Code session you started adds it to your user
  settings file, `$CLAUDE_CONFIG_DIR/settings.json` or
  `~/.claude/settings.json`, when its directory exists and the hook is not
  there, and says so on stderr. It serves only the calls after it, once
  Claude Code reloads the file, which it does for a running session
  unless another setting stops it. The edit goes into the file as written,
  through a symlink, and is skipped when the file is not plain JSON, hooks
  are disabled, or the file changed while being edited. A write Claude Code
  makes in the instant before the replacement can still be lost

So a launch has a caller only when:

- the hook ran in the Claude Code session that ran the command
- the command gave `--launch-id`. Use a fresh id for every Bash call: an id
  two calls named is `ambiguous`, and a call whose hook did not run cannot
  be told apart
- the command line is plain enough to read without running it: no `$`
  expansion, glob, `~`, substitution, subshell, group, control flow, line
  continuation or array subscript in the command or anywhere that could
  hide where it ends. Quotes, pipes, `&&`, `;`, redirections and heredocs
  are fine

What is read is the command as written. An alias or a shell function named
`hrafnar` is not seen, and a launch that never ran leaves only an inert
record: the receipt is what proves which named launch started.

## Reading a job back

`hrafnar sessions --launch ID` shows one launch and everything below it, from
what the launch recorded as it went:

- every invocation it made, in order, each with its session, harness, model,
  served model, usage, error and transcript. An invocation the launch started
  but never saw end says so. The transcript is the whole session's, and can
  hold other launches' turns; it is located as `hrafnar sessions ID` locates
  it, and is null while the session has no row in the session log
- what became of each invocation's audit row, session row and handoff:
  `done`, `skipped`, `failed`, or `unknown` when the launch died while
  writing it
- for a message, the turn it interrupted
- under each invocation, the launches it ran, the same way, recursively

`--json` prints it as one object. A launch has `launch`, `verb`,
`started_epoch`, `parent_run`, `project`, `session`, `end` (the
`exit_code` of the `hrafnar` that ran the launch, which a command run from
inside a session may report to its own caller differently, whether it
`settled`, its `refusal`, if any, and `selected`, the `run_id` of the
attempt whose result the launch reported, absent when none was
selected, and after a panic or a forced exit; null while it runs or
if it died),
`owner` (the `hrafnar` that runs it: `alive`, `gone` or `unknown`, sampled
when you ask), `caller` (when known), `interrupted`, `recovery` and
`attempts`. Each attempt has `run_id`, `predecessor`, `start` (`fresh` or
`resume`),
`started_epoch`, `session`, `harness`, `kind`, `model`, `effort`,
`served_model`, `cost_usd`, `digest` (the run summary
`hrafnar man session-log` describes, whose `exit_code` and `signal`
are the harness process's, not the launch's `end.exit_code`),
`usage_ledger`, `claudemd` (the
instruction files set for it, see `hrafnar man tree`), `harness_version`
and `reported_version` (`hrafnar man versions`), `error`, `panicked`,
`recorded`, `audit`, `sidecar`, `handoff`, `transcript` and `children`, the
launches it ran. A blocked attempt carries `blocked`; `credential`
and `auth_inputs` are included when recorded, as described in
`hrafnar man session-log`.

Text shows the selected attempt, sealed status and whether settlement
was confirmed. Each blocked attempt shows its refusal and any quota
reset even when a different attempt was selected. Each recovery names
its source attempt and kind. Its `outcome` gives the `replacement` run
ID if one was assigned, the replacement's `entry` when known, and
whether it was `selected`. An intent without an outcome is reported
as unrecorded. An uncertain entry means the replacement may have
executed.

An attempt's `usage_ledger` is what that attempt alone spent, per model
(`hrafnar man usage`), and null when none was recorded. A codex digest's
token counts are the session total codex reported, so for codex the ledger is
the only per-attempt figure. The text view shows the ledger; without one it
shows the digest's tokens, marked as the session total for codex, or says
usage was not reported when the digest marks it so. An attempt with neither
shows no usage line.

`complete` is true once the launch and every launch below it have ended and
settled: nothing more can join the tree, and each command they ran was seen
to exit. It stays false while anything is running, and for good if a
launch's `hrafnar` died before recording its end, or could not confirm its
nested commands exited. A report built from a tree that is not complete is a
snapshot.

The session and run views (`hrafnar man tree`) still work for any
invocation, including ones recorded before launches were, which `--launch`
doesn't know.

## Refusals

A launch that refused before its harness started, for one of the reasons
below, says so in its end: `refusal` has a `reason` and, when the cause is
classified, a `detail`. These preflight refusals exit 1, or 3 when
a check it ran could not be confirmed over. Provider refusals instead
appear on their attempt as `blocked`; see the exit status in
`hrafnar man run`.

- **`required_nested_broker_unavailable`**: the session's profile has
  `nested = "required"` and the socket that serves its nested `hrafnar`
  calls could not start (`hrafnar man nested`). A run started no harness; a
  message sent nothing and started no turn, though it may already have
  interrupted one, which `interrupted` shows. `detail` is
  `socket_path_too_long` when the data directory's path is too long for the
  socket, and absent otherwise.
- **`harness_version_below_minimum`**,
  **`harness_version_not_yet_supported`**,
  **`harness_version_unavailable`**: the harness is too old or too new for
  this `hrafnar`, or did not say its version. A run started no harness; a
  message sent nothing and interrupted nothing. `refusal` then also has
  `harness_version`, the whole check: what was found and the range it was
  held to (`hrafnar man versions`).

`reason` and `detail` read `unknown` when a newer `hrafnar` wrote a value
this one does not know. A refusal is recorded only when the launch ends on
it: a launch stopped by a signal, or whose end could not be recorded, has
none.
