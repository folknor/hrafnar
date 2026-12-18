# Sessions and incidents

This page covers what `hrafnar` records about each run, where it keeps those
records, and the commands that read them: `hrafnar sessions` lists and
shows sessions, `hrafnar ps` lists what is running now, and
`hrafnar incidents` lists the forensic bundles filed for suspicious codex
runs. The fields of a stored row are in
`hrafnar man session-log`.

## Where records are stored

Everything `hrafnar` records lives in one data directory on this host:
`$XDG_DATA_HOME/hrafnar`, or `~/.local/share/hrafnar` when `XDG_DATA_HOME` is
unset. `hrafnar` resolves that directory once, from its own environment, when
the command starts. A profile's `env` changes the harness's environment, not
this one, so it can't move `hrafnar`'s storage. The directory holds:

- **`sessions.jsonl`**: the session log, one row per recorded invocation
- **`sessions-private.jsonl`**: the session log for a project with
  `[_audit] private = true` (see `hrafnar man config`)
- **`audit/`**: one `audit.jsonl` per project, with each invocation's
  full prompt and response; `audit-private/` for private projects
- **`incidents/`**: the forensic bundles `hrafnar incidents` lists
- **`inflight/`**: markers for runs happening right now
- **`launches/`**: each launch's receipt, end and journal, which
  `hrafnar sessions --launch` reads (`hrafnar man launches`);
  `journal-private/` for private projects
- **`fences/`**: each session's claims: which `hrafnar` holds it, and the
  sessions `hrafnar message` refuses until you check them
  (`hrafnar man message`)
- **`teardowns.jsonl`**: the teardown log, `teardowns-private.jsonl` for
  private projects

Records stay on this host. Harness homes, such as a codex `CODEX_HOME`, are
the harness's own storage and are not part of this directory.

## What a run records

`hrafnar` appends a row to the session log when an invocation ends with a
session ID. That row is what `hrafnar message` reads to find the session's
harness, project and settings. Each row has:

- **`kind`**: `run` for a fresh session, `session` for a resume, automatic
  resumes included
- **The two prompts**: `operator_prompt` is what you asked, and
  `assembled_prompt` is exactly what that invocation received
- **The timestamp**: when the invocation completed, not when it started
- **`warmth`**: the last time the invocation showed the model answering,
  `{"at": null}` when it showed none. `hrafnar message` ages the session from
  the latest of these (`hrafnar man message`)

Some invocations go to the audit log only and never to the session log:

- a resume whose launch failed, which never established a turn
- a claude run refused credentials before doing any work
- a claude attempt abandoned for its token retry (see
  `hrafnar man claude-token`)

An automatic recovery records two rows, the dead run and its resume, in the
order they were invoked. The resume's `assembled_prompt` is the recovery
nudge, and its `operator_prompt` is still your original prompt. Both rows are
written after the recovery ends, whichever answer is displayed.

## Listing sessions

`hrafnar sessions` lists the current project's sessions, most recently touched
first. `--limit` caps the list (default 20), `--all` lists every project's,
and `-C` lists another project's. Each entry shows:

- the age of its last row: `just now`, `5m ago`, `2h10m ago`, `3d ago`, or
  `?` when the row has no usable timestamp
- the harness, archetype and `kind` of the row that opened it
- how many rows it has, its touch count
- the session ID
- the first line of the prompt that opened it, cut at 80 characters
- with `--all`, the project

## Live entries in the listing

The listing prints runs in progress before the recorded sessions, because a
row is written only when a run returns. Without these entries, a running turn
would look like an idle session showing its previous answer. The entries are:

- **`[in flight] HARNESS / turn in flight since AGE`**: a turn is running now
- **`[recording] HARNESS / waiting for the run handoff`**: the harness has
  been torn down and `hrafnar` is still recording the result
- **`[cleanup pending] HARNESS / ...`**: the `hrafnar` process that owned the
  run is gone, but its processes are still being torn down
- **`[queued] message waiting to launch`**: a `hrafnar` holds the session
  with no turn in flight: a message that hasn't launched yet, usually
  because it is waiting for the host-wide launch lock, or a run finishing up
  after its turn
- **`[ambiguous] session: ID / ...`**: more than one live run was observed
  for the session; retry shortly rather than picking one

How each state affects a new message is in `hrafnar man message`.

## What is running now

`hrafnar ps` lists what is running on this host, across every project: each
launch (a `hrafnar` run or message, `hrafnar man launches`) whose command has
not ended, oldest first. It shows every run the live entries above show
in flight, recording, cleaning up or ambiguous, and also what they cannot:
a run waiting for the host launch lock, a fresh run whose harness has not
reported its session yet, and a launch between runs. `-C` is refused. Each
launch shows:

- its state in brackets, then its id, `run` or `message`, its harness, and
  the profile entry it runs under, as `[profiles.NAME.HARNESS] (LAYER)`.
  A message shows the entry its target session was opened under instead
- one `session:` line for each of its runs observed live, with that run's
  state and `run_id`, and the last retry notice when there is one
- with no run observed, what its journal holds: no attempt yet, or its last
  attempt and whether that attempt's outcome was written. When part of the
  journal can't be read, it says so and names the latest attempt it could
  read
- `target:`, for a message, the session it was first sent to
- its project, or `not resolved yet`, its labels, and the run it is nested
  under, if any

A run's state is the one `hrafnar message` and `hrafnar interrupt` classify
its session by (`hrafnar man message`):

- **`[in flight]`**, **`[recording]`**, **`[cleanup pending]`** and
  **`[ambiguous]`**: as in the listing above
- **`[mixed]`**: its runs are in different states; each session line says
  which
- **`[no turn]`**: no run of it is observed in flight. It may not have
  started one yet, be between runs, or be finishing up
- **`[unknown]`**: a marker that could show its run cannot be read

A run that can't be joined to an open launch is listed on its own: its
launch has ended, or isn't recorded, or started while `hrafnar ps` was
reading. One whose `hrafnar` is gone while its processes are torn down is
listed this way. Records
that can't be read are listed first as `[unreadable]`.

`--label KEY=VALUE`, repeatable, keeps the launches that were given every
such label themselves. A nested launch is not matched by its parent's
labels here, and runs listed on their own are left out. `--json` prints one
object:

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

Each run has `session`, `run_id`, `predecessor`, `launch`, `harness`,
`project`, `state` (`in_flight`, `recording`, `cleanup_pending` or
`ambiguous`), `started_epoch` (when its session became known) and
`retry_notice`.

## Showing one session

`hrafnar sessions ID` shows the last row of a session, from whichever project
started it. A project whose checkout was deleted still shows. With `-C`, the
command refuses a session that doesn't belong to the selected project. The
output has:

- the harness, archetype, `kind`, touch count and age
- the project, model, effort, sandbox and each writable root, when recorded
- `parent:`, the run that started the session, when it was started from
  inside another session
- one `nested:` line for each run the session's turns started
- the run digest, when one was recorded
- for a claude or codex session, what each of its invocations spent, oldest
  first
- the transcript, for codex, claude and agy sessions
- the response, or the error when there was no response

`hrafnar transcript ID` reads that transcript itself, entry by entry
(`hrafnar man transcript`).

For a codex session, the transcript comes from the codex home saved with the
row. A row with no saved `codex_home` uses the current environment's
`CODEX_HOME`, or codex's default. The transcript section shows its path,
whether the turn completed, the last event, and any tool call still in
flight. For a claude session, it is the path of the session's transcript
under the claude config directory saved with each row, or under the current
environment's for rows without one; for an agy session, the same with agy's
data directory. When the transcript can't be found, the section says whether
it was not found, unreadable, matched more than once, or the directory
couldn't be resolved. A claude or agy transcript is found only when
every one of those directories was searched: one seen while another could
not be searched or resolved is unreadable, with the path it was seen at.

A codex transcript's final answer, when it has one, is shown in place of the
recorded response. It is marked `(recovered final answer from transcript)`
when the two differ. A completed transcript with no final answer gets a note
that the turn produced no conclusion, and the recorded response follows it.

`--json` prints the session as one JSON object instead, `--run RUN_ID`
shows one invocation, and `--launch LAUNCH_ID` one launch; without an ID,
`--json` lists invocations. Those views, and how nested runs are linked, are
in `hrafnar man tree`; `--launch` is in `hrafnar man launches`. What
sessions spent, `hrafnar sessions --usage`, and selecting sessions by
`--label` or `--claude-session`, are in `hrafnar man usage`.

## Listing incidents

`hrafnar incidents` lists the forensic bundles filed for suspicious codex
runs, such as deaths, stalls and stated failures, newest first (`--limit`,
default 20). Interrupted runs never get a bundle. Each entry shows the time,
harness, session, exit status and signal, a verdict, the codex version, and
the bundle directory. The verdicts are:

- **`turn failed: REASON`**: codex stated why the turn failed, so it is not a
  hang
- **`recovered from transcript`**: the answer was restored from the
  transcript
- **`no final answer (died)`**: the run died mid-turn
- **`completed (stream/-o truncated)`**: codex finished, but its output was
  cut off
- **`suspicious`**: none of the above could be established

A bundle has codex's stderr, the raw event stream, the digest and the
transcript excerpt, so you can diagnose the run without reproducing it. A run
reports its bundle path only when every file was written, and otherwise names
the files that failed. `hrafnar incidents` warns about any bundle whose
metadata it can't read, can't parse, or whose schema version it doesn't
support, and lists the rest.
