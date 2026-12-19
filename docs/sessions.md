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

`hrafnar ps` lists every launch on this host whose command has not ended,
including what the live entries above cannot show, such as a run waiting
for the launch lock (`hrafnar man ps`).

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
- the run digest, when one was recorded, including a provider refusal
  and any quota reset
- for a claude or codex session, what each of its invocations spent, oldest
  first
- the transcript, for codex, claude and agy sessions
- the response, or the error when there was no response

`hrafnar transcript ID` reads that transcript itself, entry by entry
(`hrafnar man transcript`).

For a codex session, archived or not, the transcript comes from the codex home
saved with the row. A row with no saved `codex_home` uses the current
environment's `CODEX_HOME`, or codex's default. The transcript section shows
its path, whether the turn completed, the last event, and any tool call still
in flight. For a claude session, it is the path of the session's transcript
under the claude config directory saved with each row, or under the current
environment's for rows without one; for an agy session, the same with agy's
data directory. When the transcript can't be found, the section says whether
it was not found, unreadable, matched more than once, or the directory
couldn't be resolved. A transcript is found only when every place it could be
was searched: one seen while another could not be searched or resolved is
unreadable, with the path it was seen at.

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
default 20). Interrupted runs never get a bundle, nor does a run codex
refused for a missing login or a usage limit with no answer, nor a codex
that exited before starting a turn: its stderr excerpt is in the digest. Each
entry shows the time,
harness, session, the harness's exit status and signal (`harness-exit=`,
`harness-signal=`), a verdict, the codex version, and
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
