# Spend

This page covers `hrafnar sessions --usage`, which reports what claude and
codex runs spent, and the spend lines `hrafnar sessions ID` shows for a
session of either.

## The report

`hrafnar sessions --usage` reports what recorded invocations spent in the
current project, or every project with `--all`. `--since 7d` (or `12h`,
`30m`, `45s`) keeps only invocations that completed within that window, and
`--json` prints the report as one object. A profile is named by its table and
config layer, so under `--all` a project-local profile of the same name in
two projects is pooled into one line.

Claude and codex invocations are counted. No per-invocation spend is
recorded for grok, maki or agy, so their invocations are left out entirely
rather than counted as having no ledger, and the report's header says so.

The report covers invocations that recorded a session row. An attempt that
left none, such as a claude login refused before any work, is only in the
audit log. Invocations are grouped by the profile their session was started
under: a message has no profile of its own and counts toward its session's.
A session with no `run` row, or more than one, is grouped as such, and as
`(no readable opener)` when a row of it could not be read.

When part of the session log could not be read, the report ends with
`incomplete:` and what was left out, and `unreadable` in its JSON lists the
same: every figure is then a lower bound, and a session can be missing its
profile or labels. An empty `unreadable` means the log was read whole.

Each group is split by harness, then by model, so a model name both
harnesses use is never pooled across them. For each harness in a group it
shows how many invocations there were, the turns they reported (a subtotal
when some reported none, which it counts), and how many had no usage ledger,
or a partial one. Then, for each model that spent:

- **input**: every input token, cache reads and writes included
- **cache read**, **cache write**: the parts of input served from and
  written to the cache. Claude splits writes into the 5-minute and 1-hour
  cache, and unclassified where it didn't say; codex cache has no such
  split
- **output** tokens, with codex's **reasoning** tokens in parentheses: they
  are part of output, not added to it
- **reported cost**, as claude reported it. Codex reports no cost, so a
  codex model shows `no reported cost`; in JSON its `cost_usd` is 0 with
  `cost_unknown` true, which means no cost was stated, not that it was free

One invocation can spend on several models, for example through a subagent,
so model figures are per model and invocation counts per harness.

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
narrow the report. Without it, the text list shows sessions with at least
one selected invocation, and leaves out turns in flight and queued messages,
which have nothing recorded yet; `--json` lists the selected invocations
themselves (`hrafnar man tree`). `--usage --by label:KEY` groups by that
label's value instead of by profile, with a group for invocations without
it.

The session list selects invocations of every harness. `--usage` counts
recorded claude and codex invocations only: it does not include the Claude
Code session that orchestrates them, or say when an item was done.

## Partial and unreported figures

A `(partial)` model or a partial ledger is the spend `hrafnar` could account
for from the records it had, not a verified total. Usually some spend is
missing from it; for codex, whose per-response records can disagree with its
own running total either way, it can also be more. A partial ledger says
which checks failed, as `partial_reasons` in JSON and after `partial:` on
the spend line of `hrafnar sessions ID`:

- **claude**: `result_without_delta` (a result stated no usage),
  `unreadable_result`, `index_out_of_sequence`, `index_repeated` (counted
  at most once), `event_after_result` (anything after the last result,
  whose usage no result stated), `unreadable_line` (a line that could have
  been a result), `stream_not_ended`, and `run_not_confirmed_clean`
  (interrupted, signalled by `hrafnar`, or an exit not confirmed a success)
- **codex**: `not_ended_cleanly` (interrupted or killed), `unreadable_record`,
  `conflicting_record` (one response, two usages), `unsettled_turn`,
  `no_baseline` and `no_end_counter` (a running total missing at either end
  of the invocation), `counter_went_backwards`, `overflow`, and
  `unreconciled` (the records and the running totals disagree)

A partial row recorded before reasons were has none, and shows plain
`(partial)`. `or more` after a claude cost means claude left a model's cost
unstated or unpriced.

If a model's token sum overflows, its line says `tokens unreported`. Its
reported cost and other models' token counts still appear. The JSON uses
`usage_unreported: true` with zero token fields and `null` for the report's
derived `total_input` and `cache_write_unclassified`.

Rows recorded without a ledger, as older claude and codex rows are, are
counted rather than summed. The cost such a claude row carries is claude's
session total, so on a message it can include the session's earlier spend,
and its line says so.

The token figures in a codex session row's digest are the session total codex
reported (`hrafnar man session-log`), so on a message they normally include
every earlier invocation's spend. The
ledger is the per-invocation figure, and the report sums ledgers only.

## One session

`hrafnar sessions ID` for a claude or codex session shows a `spend per
invocation:` line for each of its invocations, oldest first, so what the
session's first run spent stays visible after a message. Its `--json`
carries the same as `spend`, each entry with `cost_usd` and `usage_ledger`;
the row fields are in `hrafnar man session-log`. In a ledger and in the
report, `input` is uncached input only, and `reasoning_output` is present
where nonzero. The report's JSON adds `total_input` and
`cache_write_unclassified` beside each model's figures.
