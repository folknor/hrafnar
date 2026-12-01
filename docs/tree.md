# Nested runs and job trees

This page covers how `hrafnar` records which run started which, and how to
read a job's whole tree back, as text or as JSON. What each session row holds
is in `hrafnar man sessions`.

## How a nested run is linked

A `hrafnar` command run inside a session is relayed by the `hrafnar` that
launched the session (`hrafnar man run`). That `hrafnar` stamps the command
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

## Machine-readable output

`--json` prints a session or a run as one JSON object instead of text:

- **a session**: `session_id`, `harness`, `project`, `archetype`, `kind`,
  `touches`, `model`, `effort`, `sandbox`, `parent`, `transcript`, and the
  latest row's `digest`, `response` and `error` as recorded. `invocations`
  lists each invocation with its `run_id`, `parent_run`, `kind`, `timestamp`,
  `source` and `digest`, and its `children`
- **a run**: the invocation's `run_id`, `parent_run`, `session`, `harness`,
  `project`, `kind`, `timestamp`, `source`, `digest`, `response` and
  `error`, with its `parent` and `children`

`parent` has the parent's `run_id`, its `session`, and `resolved`, which is
false when that run was not recorded. Each child has its `run_id`, `session`
(null when it has none), `harness`, `kind` and `source`. `source` is
`session_log`, or `audit` for an invocation recorded in the audit log only.
`transcript` has a `status`: `found` with a `path`, `ambiguous` with `paths`,
`absent`, `unreadable` with an `error`, or `unknown_home`. It is null for a
harness whose transcript `hrafnar` doesn't locate.

## Walking a job's tree

Start at the root session and follow each child with
`hrafnar sessions --run RUN_ID --json`, which names that invocation exactly.
A child's `session` is the session it ran in, or asked to run in. It can be
an older session with turns from other jobs, or, for an audit-only attempt,
a session with no session-log row at all, so open it for its transcript and
history, not to walk the tree.
