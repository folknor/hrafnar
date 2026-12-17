# Nested runs and job trees

This page covers how `hrafnar` records which run started which, how to name
a launch, and how to read a job's whole tree back, as text or as JSON. What
each session row holds is in `hrafnar man session-log`.

## How a nested run is linked

A `hrafnar` command run inside a session is relayed by the `hrafnar` that
launched the session (`hrafnar man run`). That `hrafnar` stamps the command
with the invocation it came from, so whatever the command records names its
parent. The link is set by `hrafnar`, never taken from what the session
printed, so a session can neither invent a nested run nor hide one.

The unit is the invocation, one launch of one harness, named by its
`run_id`. A session can span several invocations (a message, an automatic
recovery), and an invocation can have no session of its own: a claude run
refused credentials before doing any work, or a message whose launch failed,
is recorded in the audit log only. So a job's tree is a tree of invocations:

- `hrafnar sessions ID` lists, under `nested:`, the runs each of the
  session's invocations started, each with its harness, `kind`, session and
  `run_id`
- `hrafnar sessions --run RUN_ID` shows one invocation, its parent and the
  runs it started, whether or not it has a session. A bare ID that names an
  invocation and no session is shown the same way; one that names both is
  refused, and `--run` picks the invocation
- `parent:` on a session is the run that started it. A later message from
  another session makes the session a nested run of that one too, without
  changing its parent

Rows are written when an invocation ends, so a parent can appear after its
nested runs, and one whose rows were never written never appears. Its
`run_id` is then shown as not recorded.

## Machine-readable output

`--json` prints a session, a run or a listing as one JSON object instead of
text:

- **a session**: `session_id`, `harness`, `project`, `archetype`, `kind`,
  `touches`, `opened`, `model`, `effort`, `served_model`, `sandbox`,
  `parent`, `transcript`, and the latest row's `digest`, `response` and
  `error` as recorded. `invocations` lists each invocation with its
  `run_id`, `parent_run`, `kind`, `timestamp`, `started_epoch`, `source`,
  `launch`, `served_model`, `digest`, `caller`, `operator_prompt` and
  `assembled_prompt`, and its `children`
- **a run**: the invocation's `run_id`, `parent_run`, `session`, `harness`,
  `project`, `kind`, `timestamp`, `started_epoch`, `source`, `launch`,
  `served_model`, `digest`, `usage_ledger`, `caller`, `response`, `error`,
  `operator_prompt` and `assembled_prompt`, with its `parent` and `children`
- **the invocations a listing selects**: under "Listing invocations" below
- **a launch**: under "Reading a job back" below

`operator_prompt` is what was asked: the brief a run was launched with, or
the text of a message. `assembled_prompt` is what the invocation was sent,
which for an automatic recovery is its nudge while the brief stays the
original. Each is a preview: `text`, the first 2000 characters, `chars`, the
whole prompt's length, and `truncated`. An invocation recorded in the audit
log only before it kept the brief has a null `operator_prompt`, and one a
crashed `hrafnar` recorded without knowing what it was sent has both null.
A session's `opened` is the brief of the run that opened it, null when it
has no `run` row or more than one. `usage_ledger` is what the invocation
spent, per model (`hrafnar man usage`). `timestamp` is when an invocation
ended; `started_epoch` is when it began, in seconds: after any wait for the
launch lock, so a recovery or a retry has its own. It is null on records
older than it, and on an invocation refused before it began.

`parent` has the parent's `run_id`, its `session`, and `resolved`, which is
false when that run was not recorded. Each child has its `run_id`, `session`
(null when it has none), `harness`, `kind`, `source` and `launch`. `source`
is `session_log`, or `audit` for an invocation recorded in the audit log
only. A session's `served_model` and each invocation's are what the harness
reported serving. `transcript` has a `status`: `found` with a `path`,
`ambiguous` with the `paths` seen, `absent`, `unreadable` with an `error`
(and, for claude, the one path the rest of the search saw, if any, in
`paths`), or `unknown_home`. It is null for a harness whose transcript
`hrafnar` doesn't locate.

## Listing invocations

`hrafnar sessions --json` with no ID prints every recorded invocation of the
current project, or of every project with `--all`, as `invocations`, oldest
first by completion time. Invocations that completed in the same second keep
the order the session log holds them in, which puts a recovery after the run
it recovered; any other same-second order is arbitrary. `--label` and
`--claude-session` select invocations (`hrafnar man usage`), each selector
holding on the invocation itself, never on another turn of its session.
Every match is listed; `--limit N` keeps the most recent `N`. No match is an
empty list.

Each has `run_id` (null on rows recorded before run ids were), `session`,
`harness`, `kind`, `timestamp`, `epoch_secs`, `started_epoch`, `project`,
`launch`, `parent_run`, `labels`, `claude_code_session`, `usage_ledger` and
`caller`.
`labels` are those a query counts the invocation under, inherited ones
included; `caller` is always the row's own, never its session opener's.
`usage_ledger` is that row's own spend, null where none was recorded, so
one listing reads both which invocations ran and what each spent, as
`--usage` sums it. Where two rows share a `run_id`, each keeps its own,
while `--run` shows the first. The object also
has `all_projects` and, when selecting, `selected`. Invocations recorded in
the audit log only are not listed; `--launch` shows them.

## Launches

A launch is one `hrafnar` command that runs a harness: a run, or a message.
It is recorded from the moment it starts, before it waits for anything, and
can make more than one invocation: an automatic recovery, or a message it
takes into its session. A command from inside a session is a launch of its
own, a child of the invocation that ran it.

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
inside a session may report to its own caller differently, and whether it
`settled`; null while it runs or if it died), `owner` (the
`hrafnar` that runs it: `alive`, `gone` or `unknown`, sampled when you ask),
`caller` (when known), `interrupted` and `attempts`. Each attempt has
`run_id`, `predecessor`, `start` (`fresh` or `resume`), `started_epoch`,
`session`, `harness`, `kind`, `model`, `effort`, `served_model`,
`cost_usd`, `digest`, `usage_ledger`, `error`, `panicked`, `recorded`,
`audit`, `sidecar`, `handoff`, `transcript` and `children`, the launches it
ran.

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

The session and run views above still work for any invocation, including
ones recorded before launches were, which `--launch` doesn't know.
