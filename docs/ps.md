# What is running now

This page covers `hrafnar ps`: every launch on this host whose command has
not ended, the state of each, and its `--json` form. Recorded sessions are
in `hrafnar man sessions`.

## What it lists

`hrafnar ps` lists what is running on this host, across every project: each
launch (a `hrafnar` run or message, `hrafnar man launches`) whose command has
not ended, oldest first. It shows every run
`hrafnar sessions` shows live, and also what its listing cannot:
a run waiting for the host launch lock, a fresh run whose harness has not
reported its session yet, and a launch between runs. Each launch shows:

- its state in brackets, then its id, `run` or `message`, its harness, and
  the profile entry it runs under, as `[profiles.NAME.HARNESS] (LAYER)`.
  A message shows the entry its target session was opened under instead
- one `session:` line for each of its runs observed live, with that run's
  state and `run_id`, how long ago its harness last printed anything, and
  the last retry notice when there is one
- with no run observed, what its journal holds: no attempt yet, or its last
  attempt and whether that attempt's outcome was written. When part of the
  journal can't be read, it says so and names the latest attempt it could
  read
- `target:`, for a message, the session it was first sent to
- its project, or `not resolved yet`, its labels, the Claude Code session it
  was made from, and the run it is nested under, if any

A run's state is the one `hrafnar message` and `hrafnar interrupt` classify
its session by (`hrafnar man message`):

- **`[in flight]`**: a turn is running now
- **`[recording]`**: the harness has been torn down and `hrafnar` is still
  recording the result
- **`[cleanup pending]`**: the `hrafnar` process that owned the run is
  gone, but its processes are still being torn down
- **`[ambiguous]`**: more than one live run was observed for the session;
  retry shortly rather than picking one
- **`[mixed]`**: its runs are in different states; each session line says
  which
- **`[no turn]`**: no run of it is observed in flight. It may not have
  started one yet, be between runs, or be finishing up
- **`[unknown]`**: a marker that could show its run cannot be read

`last output` helps tell a hung turn from a slow one, but silence is no
proof: a harness prints nothing during a long command or a long thought.
Claude's reports that a tool or hook is still running don't count as output.
The time can lag by about 15 seconds. It is missing when `hrafnar` has seen
no output yet, and always for grok, which prints only when it ends.
`hrafnar transcript` shows what the session did last. A claude turn whose
answer is there but which stays in flight is usually waiting for a Stop
hook; `hrafnar interrupt` ends it and keeps the answer
(`hrafnar man failures`).

A run that can't be joined to an open launch is listed on its own: its
launch has ended, or isn't recorded, or started while `hrafnar ps` was
reading. One whose `hrafnar` is gone while its processes are torn down is
listed this way. Records
that can't be read are listed first as `[unreadable]`.

## Narrowing the list

Selectors combine: a launch must match every one given. They work the same
with `--json` and `--watch`.

- **`-C PROJECT`** keeps what runs in one project, named or given as a path
  (`hrafnar man projects`). A launch whose project is not resolved yet stays
  listed, since it may turn out to be there. Runs listed on their own are
  kept when they are in the project
- **`--claude-session ID`** keeps the launches made from inside that Claude
  Code session, nested ones included. From a command that session runs, its
  id is `$CLAUDE_CODE_SESSION_ID`
- **`--label KEY=VALUE`**, repeatable, keeps the launches that were given
  every such label themselves. A nested launch is not matched by its
  parent's labels here

`--claude-session` and `--label` leave out runs listed on their own, which
record neither. To check for those too, run `hrafnar ps` without them.
`[unreadable]` records are listed whatever is selected.

## JSON snapshots

`hrafnar ps --json` prints one snapshot and exits. To follow changes, run
`hrafnar ps --json --watch`. You get the current snapshot immediately,
then one complete snapshot per line whenever the selected listing changes.
Replace the previous snapshot with each new one.

When the last matching launch ends, you get a snapshot with an empty
`launches` array. The watch continues until you interrupt it or close the
pipe. Brief states between samples can be missed.

Each snapshot is a JSON object with these fields.

- **`launches`**: each with `launch`, `verb`, `started_epoch`,
  `parent_run`, `labels`, `claude_code_session`, `caller`, `owner` (`alive`,
  or `unknown` when whether its `hrafnar` still runs can't be told),
  `project`, `target`, `harness`, `profile` (`table` and `layer`),
  `attempts`, `state` (`in_flight`, `recording`, `cleanup_pending`,
  `ambiguous`, `mixed`, `no_turn` or `unknown`), `runs`, for a message
  `opener_profile`, the profile entry its `target` was opened under, and
  `unreadable` when part of its journal could not be read. Each attempt
  has `run_id`, `predecessor`, `start`, `started_epoch`, `session` and
  `outcome`, whether its outcome was written. `harness` and `project` come
  from its runs when its journal doesn't name them
- **`runs_without_launch`**: runs listed on their own
- **`unreadable`**: the markers, launch records and session-log rows that
  could not be read. Empty, with no launch's own `unreadable`, means
  everything was
- **`selected`**: the labels selected, when any are
- **`selected_claude_session`**, **`selected_project`**: the session and the
  project's root, when selected

Each run has `session`, `run_id`, `predecessor`, `launch`, `harness`,
`project`, `state` (`in_flight`, `recording`, `cleanup_pending` or
`ambiguous`), `started_epoch` (when its session became known),
`last_output_epoch` (null when not known) and `retry_notice`.
