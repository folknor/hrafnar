# Claude spend

This page covers `hrafnar sessions --usage`, which reports what claude runs
spent, and the spend lines `hrafnar sessions ID` shows for a claude session.

## The report

`hrafnar sessions --usage` reports what recorded claude invocations spent in
the current project, or every project with `--all`. `--since 7d` (or `12h`,
`30m`, `45s`) keeps only invocations that completed within that window, and
`--json` prints the report as one object. A profile is named by its table and
config layer, so under `--all` a project-local profile of the same name in
two projects is pooled into one line.

The report covers invocations that recorded a session row. An attempt that
left none, such as a claude login refused before any work, is only in the
audit log. Invocations are grouped by the profile their session was started
under: a message has no profile of its own and counts toward its session's.
A session with no `run` row, or more than one, is grouped as such.

For each profile it shows how many invocations there were, the turns they
reported (a subtotal when some reported none, which it counts), and how many
had no usage ledger, or a partial one. Then, for each model that spent:

- **input**: every input token, cache reads and writes included
- **cache read**, **cache write**: the cache traffic, writes split into the
  5-minute and 1-hour cache, and unclassified where claude didn't say
- **output** tokens
- **reported cost**, as claude reported it

One invocation can spend on several models, for example through a subagent,
so model figures are per model and invocation counts per profile.

## Labels and the launching session

`--label KEY=VALUE`, repeatable, tags a run or a message, for example
`--label item=BUG-717 --label role=implementer`. A key is 1 to 64 lowercase
letters, digits, `_`, `.` or `-`; a value 1 to 256 characters. Every row the
launch writes records its labels as given.

A query counts an invocation under its own labels, and per key it lacks:

- a fresh run takes the labels of the run whose session started it, so a
  worker's untagged helper counts under the worker's item
- a message takes the labels of the run that opened its session, never the
  sender's: it continues that worker, so its spend is that worker's

A key neither supplies stays missing. A worker that starts work on another
item labels that launch.

A message's fallback needs its session to have exactly one recorded run;
with none or several, it lends nothing.

Each row also records the Claude Code session that started the `hrafnar`
tree it belongs to, from `CLAUDE_CODE_SESSION_ID`, when there was one. Every
run nested under it carries the same one. It joins what one orchestrator
started, which can span several items. `hrafnar sessions --launch ID` shows
a launch's labels and session.

`hrafnar sessions --label KEY=VALUE` and `--claude-session ID` select
invocations, every selector on the same invocation. With `--usage` they
narrow the report; without it, the list shows sessions with at least one
selected invocation, and leaves out turns in flight and queued messages,
which have nothing recorded yet. `--usage --by label:KEY` groups by that
label's value instead of by profile, with a group for invocations without
it.

The session list selects invocations of every harness. `--usage` counts
recorded claude invocations only: it does not include the Claude Code
session that orchestrates them, or say when an item was done.

## Partial and missing figures

A `(partial)` model or a partial ledger is a lower bound: the run was
interrupted, stopped or ended badly, or some of its usage was never
reported or could not be read. `or more` after a cost means claude left a
model's cost unstated or unpriced. Rows written before the ledger existed
have none, and are counted rather than summed. The cost such a row carries is
claude's session total, so on a message it can include the session's earlier
spend, and its line says so.

## One session

`hrafnar sessions ID` for a claude session shows a `spend per invocation:`
line for each of its invocations, oldest first, so what the session's first
run spent stays visible after a message. Its `--json` carries the same as
`spend`, each entry with `cost_usd` and `usage_ledger`; the row fields are in
`hrafnar man sessions`. The report's JSON adds `total_input` and
`cache_write_unclassified` beside each model's figures, whose `input` is
uncached input only, as claude counts it.
