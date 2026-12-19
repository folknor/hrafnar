# Nested runs and job trees

This page covers how `hrafnar` records which run started which, and how to
read sessions, runs and listings back, as text or as JSON. Launches, their
ids and how to read a whole job back from one are in `hrafnar man launches`.
What each session row holds is in `hrafnar man session-log`.

## How a nested run is linked

A `hrafnar` command run inside a session is relayed by the `hrafnar` that
launched the session (`hrafnar man nested`). That `hrafnar` stamps the command
with the invocation it came from, so whatever the command records names its
parent. The link is set by `hrafnar`, never taken from what the session
printed, so a session can neither invent a nested run nor hide one.

The unit is the invocation, one launch of one harness, named by its
`run_id`. A session can span several invocations (a message, an automatic
recovery), and an invocation can have no session of its own: a claude attempt
abandoned for its token retry, or a message whose launch failed, is recorded
in the audit log only. So a job's tree is a tree of invocations:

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

These commands read the audit log of every project as well as the session
log. An audit line that does not read is skipped and warned about once per
file, as the session log's are (`hrafnar man session-log`); a line written
before runs had ids is not an invocation and is passed over in silence. A run
that is not found is never reported as unrecorded when an audit line or a
session-log row naming it could not be read, or when an audit or session log
file could not be read at all: the error says which, and where.

A recorded refusal shows its `blocked:` line and quota reset, when
applicable. The session view uses its latest session row and shows a
later audit-only refusal separately, with a run ID to look up. A
blocked row does not recover an answer from the transcript.

## Machine-readable output

`--json` prints a session, a run or a listing as one JSON object instead of
text:

- **a session**: `session_id`, `harness`, `project`, `archetype`, `kind`,
  `touches`, `opened`, `model`, `effort`, `served_model`, `sandbox`,
  `parent`, `transcript`, and the latest row's `digest`, `response` and
  `error` as recorded. `invocations` lists each invocation with its
  `run_id`, `parent_run`, `kind`, `timestamp`, `started_epoch`, `source`,
  `launch`, `served_model`, `digest`, `claudemd`, `harness_version`,
  `reported_version`, `caller`, `operator_prompt` and `assembled_prompt`,
  and its `children`
- **a run**: the invocation's `run_id`, `parent_run`, `session`, `harness`,
  `project`, `kind`, `timestamp`, `started_epoch`, `source`, `launch`,
  `served_model`, `digest`, `usage_ledger`, `claudemd`, `harness_version`,
  `reported_version`, `caller`, `response`, `error`, `operator_prompt` and
  `assembled_prompt`, with its `parent` and `children`
- **the invocations a listing selects**: under "Listing invocations" below
- **a launch**: `hrafnar man launches`

The session's latest row, its invocation list and the run view expose
`blocked`, `credential` and `auth_inputs` when recorded. Text views show
these facts for the displayed row or run. `auth_inputs: null` means no
spawn was requested, and an empty array means a spawn was requested
with neither tracked variable. Text names the credential source, then
each supplied variable and its origin, or says no tracked variables
were supplied. See `hrafnar man session-log`.

`operator_prompt` is what was asked: the brief a run was launched with, or
the text of a message. `assembled_prompt` is what the invocation was sent,
which for an automatic recovery is its nudge while the brief stays the
original. Each is a preview: `text`, the first 2000 characters, `chars`, the
whole prompt's length, and `truncated`. Either can be null on an older record
that only the audit log holds.
A session's `opened` is the brief of the run that opened it, null when it
has no `run` row or more than one. `usage_ledger` is what the invocation
spent, per model (`hrafnar man usage`). `timestamp` is when an invocation
ended; `started_epoch` is when it began, in seconds: after any wait for the
launch lock, so a recovery or a retry has its own. It is null on records
older than it, and on an invocation refused before it began.

`claudemd`, in every view that has it, is the recorded setting
(`hrafnar man instructions`): the absolute paths of the files the invocation
was to have claude read, never what they held. It is recorded before the
files are opened, so a failed invocation can name files claude never got. It
is `[]` when the profile named none, and null when the run had no
`claudemd` or its paths did not resolve. These views also show null for an
invocation only the audit log holds, where `--launch`, which reads the
launch's own record, can still have the paths.

`harness_version` is the version check the invocation's harness passed, and
`reported_version` what claude said of itself (`hrafnar man versions`). Both
are null on records older than them, and like `claudemd` for an invocation
only the audit log holds.

`parent` has the parent's `run_id`, its `session`, and `resolved`, which is
false when that run was not recorded. Each child has its `run_id`, `session`
(null when it has none), `harness`, `kind`, `source` and `launch`. `source`
is `session_log`, or `audit` for an invocation recorded in the audit log
only. A session's `served_model` and each invocation's are what the harness
reported serving. `transcript` has a `status`: `found` with a `path`,
`ambiguous` with the `paths` seen, `absent`, `unreadable` with an `error`
(and, for claude and agy, the one path the rest of the search saw, if any, in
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
`launch`, `parent_run`, `labels`, `claude_code_session`, `usage_ledger`,
`claudemd`, `harness_version`, `reported_version` and `caller`.
`labels` are those a query counts the invocation under, inherited ones
included; `caller` is always the row's own, never its session opener's.
`usage_ledger` is that row's own spend, null where none was recorded, so
one listing reads both which invocations ran and what each spent, as
`--usage` sums it. Where two rows share a `run_id`, each keeps its own,
while `--run` shows the first. The object also
has `all_projects`, `unreadable`, what of the session log could not be read
(any entry means invocations or inherited labels can be missing), and, when
selecting, `selected`. Invocations recorded in the audit log only are not
listed; `--launch` shows them.
