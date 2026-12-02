# Nested runs and job trees

This page covers how `hrafnar` records which run started which, how to name
a launch, and how to read a job's whole tree back, as text or as JSON. What
each session row holds is in `hrafnar man sessions`.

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
  `touches`, `model`, `effort`, `served_model`, `sandbox`, `parent`,
  `transcript`, and the latest row's `digest`, `response` and `error` as
  recorded. `invocations` lists each invocation with its `run_id`,
  `parent_run`, `kind`, `timestamp`, `source`, `launch`, `served_model` and
  `digest`, and its `children`
- **a run**: the invocation's `run_id`, `parent_run`, `session`, `harness`,
  `project`, `kind`, `timestamp`, `source`, `launch`, `served_model`,
  `digest`, `response` and `error`, with its `parent` and `children`
- **a launch**: under "Reading a job back" below

`parent` has the parent's `run_id`, its `session`, and `resolved`, which is
false when that run was not recorded. Each child has its `run_id`, `session`
(null when it has none), `harness`, `kind`, `source` and `launch`. `source`
is `session_log`, or `audit` for an invocation recorded in the audit log
only. A session's `served_model` and each invocation's are what the harness
reported serving. `transcript` has a `status`: `found` with a `path`,
`ambiguous` with `paths`, `absent`, `unreadable` with an `error`, or
`unknown_home`. It is null for a harness whose transcript `hrafnar` doesn't
locate.

## Launches

A launch is one `hrafnar` command that runs a harness: a run, or a message.
It is recorded from the moment it starts, before it waits for anything, and
can make more than one invocation: an automatic recovery, or a claude token
retry. A command from inside a session is a launch of its own, a child of
the invocation that ran it.

Name a launch with `--launch-id ID`: 1 to 128 letters, digits, `-` or `_`,
never used before on this host. A used id is refused before anything runs.
Without it, `hrafnar` picks one and prints `launch: ID` as the first line on
stderr. A command run from inside a session prints its output only when it
ends, so to know the id while it runs, pass your own. A dry run is not a
launch and refuses `--launch-id`.

## Reading a job back

`hrafnar sessions --launch ID` shows one launch and everything below it, from
what the launch recorded as it went:

- every invocation it made, in order, each with its session, harness, model,
  served model, usage, error and transcript. An invocation the launch started
  but never saw end says so. The transcript is the whole session's, and can
  hold other launches' turns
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
`interrupted` and `attempts`. Each attempt has `run_id`, `predecessor`,
`start`, `session`, `harness`, `kind`, `model`, `effort`, `served_model`,
`cost_usd`, `digest`, `error`, `panicked`, `recorded`, `audit`, `sidecar`,
`handoff`, `transcript` and `children`, the launches it ran.

`complete` is true once the launch and every launch below it have ended and
settled: nothing more can join the tree, and each command they ran was seen
to exit. It stays false while anything is running, and for good if a
launch's `hrafnar` died before recording its end, or could not confirm its
nested commands exited. A report built from a tree that is not complete is a
snapshot.

The session and run views above still work for any invocation, including
ones recorded before launches were, which `--launch` doesn't know.
