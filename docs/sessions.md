# Sessions and incidents

This page covers what `hrafnar` records about each run, where it keeps those
records, and the two commands that read them: `hrafnar sessions` lists and
shows sessions, and `hrafnar incidents` lists the forensic bundles filed for
suspicious codex runs. The fields of a stored row are listed under "The
session log".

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
  `hrafnar sessions --launch` reads (`hrafnar man tree`); `journal-private/`
  for private projects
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
- a claude attempt abandoned for its token retry (see `hrafnar man config`)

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
- the transcript, for codex and claude sessions
- the response, or the error when there was no response

`hrafnar transcript ID` reads that transcript itself, entry by entry
(`hrafnar man transcript`).

For a codex session, the transcript comes from the codex home saved with the
row. A row with no saved `codex_home` uses the current environment's
`CODEX_HOME`, or codex's default. The transcript section shows its path,
whether the turn completed, the last event, and any tool call still in
flight. For a claude session, it is the path of the session's transcript
under the claude config directory saved with each row, or under the current
environment's for rows without one. When the transcript can't be found, the
section says whether it was not found, unreadable, matched more than once, or
the directory couldn't be resolved.

A codex transcript's final answer, when it has one, is shown in place of the
recorded response. It is marked `(recovered final answer from transcript)`
when the two differ. A completed transcript with no final answer gets a note
that the turn produced no conclusion, and the recorded response follows it.

`--json` prints the session as one JSON object instead, `--run RUN_ID`
shows one invocation, and `--launch LAUNCH_ID` one launch; without an ID,
`--json` lists invocations. All of these, and how nested runs are linked, are
in `hrafnar man tree`. What sessions spent, `hrafnar sessions --usage`, and
selecting sessions by `--label` or `--claude-session`, are in
`hrafnar man usage`.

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

## The session log

The session log has one JSON object per line, so `jq` answers what the
listing doesn't. Concurrent writers take turns appending. A line left
incomplete by a failed write is closed off before the next row, and readers
skip any malformed line with a warning while keeping the rows around it.

The fields of a row are:

- **`session_id`**, **`kind`**, **`timestamp`**, **`epoch_secs`**: the
  session, the row kind, and the completion time as text and as seconds
- **`provider`**: the harness
- **`project`**, **`hostname`**, **`audit_id`**: where the run happened
- **`archetype`**, **`model`**, **`effort`**: what was requested
- **`profile_origin`**: the config layer and table the profile came from,
  absent for a manual message
- **`env_keys`**: the names of the profile's env variables, never values
- **`sandbox`**: the sandbox level, absent for claude and maki
- **`provider_sandbox`**: grok's own permission selector, grok rows only
- **`writable_roots`**: roots granted beyond the harness's defaults
- **`codex_home`**: the codex home the run used, codex rows only
- **`claude_config_dir`**: the claude config directory the run used, claude
  rows only
- **`run_id`**: the invocation, the node a nested run's parent names
- **`parent_run`**: the invocation that ran this command from inside its
  session, absent for a command you typed
- **`launch`**: the launch the invocation belongs to
- **`operator_prompt`**, **`assembled_prompt`**: the two prompts
- **`response`**, **`error`**: the answer, or why there was none
- **`digest`**: the flat run summary: exit, capture, turns and token usage.
  Codex, claude and maki record it on every turn; grok only when something
  went wrong. `usage_unreported` is true when the harness never reported its
  totals, so the zeros beside it mean unknown. A codex digest's tokens are
  the session's running total, earlier invocations included; the
  invocation's own are its `usage_ledger`. Its `permission_denials`
  counts the tool calls claude's or maki's permission gate refused, and
  `denied` describes the first few
- **`served_model`**, **`cost_usd`**, **`grok_trust`**, **`leftovers`**:
  what the harness reported serving, and what the run left running. For
  claude with a `usage_ledger`, `cost_usd` is its sum; without one, it can
  include the session's earlier spend
- **`prompt_cache_ttl`**: claude only, the prompt cache TTL `hrafnar` set,
  absent when none was
- **`labels`**: the launch's `--label`s, as given
- **`claude_code_session`**: the Claude Code session that started this
  `hrafnar` tree (`hrafnar man usage`)
- **`usage_ledger`**: claude and codex. What the invocation spent, per model:
  `input` (uncached only), `cache_read`, `cache_write`, `cache_write_5m`,
  `cache_write_1h`, `output`, `reasoning_output` (part of `output`) and
  `cost_usd`. `complete` is false when the run was interrupted or some of its
  usage went unreported or could not be reconciled (`hrafnar man usage`).
  For claude, the digest's token usage is the main agent's; the ledger also
  counts subagents
- **`transcript_span`**: claude and codex. The part of the session's
  transcript the invocation appended, `path`, `start`, `end` and `sha256`
  (`hrafnar man transcript`); absent when it could not be established
- **`credential`**: `token_command` on every row of a claude session created
  with a token from the global `claude_token_command`
- **`hrafnar_version`**: the `hrafnar` version that wrote the row

Some rows on disk lack the optional fields; a missing field means it wasn't
recorded. A message inherits only the requested settings from a row: the
served model, cost, trust and leftovers are evidence, never settings.

These queries select runs that captured no answer, and runs at the
`workspace-write` sandbox level, from the default data directory:

```sh
jq 'select(.digest.captured == false)' ~/.local/share/hrafnar/sessions.jsonl
jq 'select(.sandbox == "workspace-write")' ~/.local/share/hrafnar/sessions.jsonl
```
