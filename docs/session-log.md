# The session log

The session log has one JSON object per line, so `jq` answers what
`hrafnar sessions` doesn't. A line left incomplete by a failed write is
closed off before the next row. A line that does not read as a row is
skipped, and the rows around it are kept. A command whose output or
decision rests on the log warns once per log file: how many lines it skipped,
the line numbers of the first and last, and why the first did not read. It
warns again only if what it reads changes. The one read that never warns is
a run's check, at the end of its turn, for a message waiting to continue it.

## Rows that can't be read

`hrafnar` never takes a session for unrecorded because its row can't be read.
A row that can't be read but names a session, or a log file that can't be
read at all, has these effects:

- `hrafnar message ID` refuses the session before it interrupts anything,
  even when other rows of it read: the settings, credential source and cache
  age it would continue on come from all of them. `--no-continue` and
  `--launch`, which only hand the message to a run in flight, still work
- `hrafnar sessions ID` and `hrafnar transcript ID` refuse a session with no
  other row, and show one with another row from what was read. A transcript
  is also still found through a run in flight
- `hrafnar sessions --usage` and `hrafnar sessions --json` list the problem,
  since what they count or list can be incomplete

The refusal names the file and line. Repair the line, or delete it to go on
with what the rest of the log says; a file that can't be read at all needs
its access restored. A damaged line that names a run is never taken for no
record of that run by `hrafnar sessions --run` (`hrafnar man tree`). A
damaged line that names neither a session nor a run refuses nothing.

## The fields of a row

- **`session_id`**, **`kind`**, **`timestamp`**, **`epoch_secs`**: the
  session, the row kind, and the completion time as text and as seconds
- **`started_epoch`**: when the invocation began, after any wait for the
  launch lock
- **`provider`**: the harness
- **`project`**, **`hostname`**, **`audit_id`**: where the run happened
- **`archetype`**, **`model`**, **`effort`**: what was requested
- **`profile_origin`**: the config layer and table the profile came from,
  absent for a manual message
- **`env_keys`**: the names of the profile's env variables, never values
- **`sandbox`**: the sandbox level, absent for claude and maki, and for an
  agy run on agy's own settings
- **`provider_sandbox`**: grok's own permission selector, grok rows only
- **`writable_roots`**: roots granted beyond the harness's defaults
- **`codex_home`**: the codex home the run used, codex rows only
- **`claude_config_dir`**: the claude config directory the run used, claude
  rows only
- **`grok_home`**: the grok home the run used, grok rows only
- **`run_id`**: the invocation, the node a nested run's parent names
- **`parent_run`**: the invocation that ran this command from inside its
  session, absent for a command you typed
- **`launch`**: the launch the invocation belongs to
- **`operator_prompt`**, **`assembled_prompt`**: the two prompts
- **`response`**, **`error`**: the turn's text or the error when no turn
  was established. For a refused turn, `blocked` carries the refusal and
  `response` holds any interim text, or an empty string
- **`digest`**: the flat run summary: exit, capture, turns and token usage.
  Its `exit_code` and `signal` are the harness process's, not hrafnar's own
  exit status.
  Codex, claude, maki and agy record it on every turn; grok only when
  something went wrong. A claude, maki, agy or grok process that started
  but established no turn writes no row here; its audit log entry, which
  `hrafnar sessions --run` and `--launch` show, has a digest beside its
  `error`. There `no_turn` is `confirmed` when nothing the process printed
  could have been a turn (its `turns` is then 0) or `unknown` when that
  could not be told, and `stderr` holds an excerpt of what it printed
  there, if anything. `no_turn` is never present for a turn, and `stderr`
  only for one that died with nothing else saying why. `turns` is null
  when the turn count is unknown, and on a claude or maki row a `turns` of
  0 beside `usage_unreported` also means unknown, unless `no_turn` is
  `confirmed`.
  `usage_unreported` is true when the invocation's
  whole token usage could not be established, so the zeros beside it mean
  unknown. This includes missing or unreadable counters and token totals
  that exceed the counter range. The turn count can still be known. A
  codex digest's tokens are what codex reported on the invocation's
  completed turns: normally the session's running total, earlier
  invocations included, though they can omit spend after codex resets
  its counters on a context-window overflow or when a response carried
  no usage. The invocation's own are its `usage_ledger`. An agy
  digest's tokens are the invocation's own; a process agy did not finish
  (interrupted, stopped or ended badly) leaves them unreported unless
  that process opened the conversation and its result states the running
  total. Its `permission_denials` counts the
  tool calls claude's, maki's or agy's permission gate refused, and
  `denied` describes the first few; maki's number is a lower bound
  (`hrafnar man denials`); `denial_continuations` counts the
  times `hrafnar` continued an agy session past a turn a denial cut short
- **`served_model`**, **`cost_usd`**, **`grok_trust`**, **`leftovers`**:
  what the harness reported serving, and what the run left running. For
  claude with a `usage_ledger`, `cost_usd` is its sum; without one, it can
  include the session's earlier spend
- **`prompt_cache_ttl`**: claude only, the prompt cache TTL `hrafnar` set,
  absent when none was
- **`context_window`**: claude and codex, the context window in tokens
  `hrafnar` set, absent when none was
- **`claudemd`**: claude only, the absolute paths of the files the run asked
  claude to read in place of the ones it finds itself, recorded once
  resolved, so also on an attempt that failed afterwards, before claude
  started or after. `[]` when the profile named none; absent when the run
  had no `claudemd` setting, or its paths did not resolve
- **`harness_version`**: the version check the run's harness passed before
  it was started, the same on every invocation of one launch. Its fields are
  in `hrafnar man versions`
- **`reported_version`**: claude only, the version claude stated when it
  started, absent when it stated none
- **`labels`**: the launch's `--label`s, as given
- **`claude_code_session`**: the Claude Code session that started this
  `hrafnar` tree (`hrafnar man usage`)
- **`caller`**: which agent of a Claude Code session sent the launch, when
  known (`hrafnar man launches`)
- **`usage_ledger`**: claude and codex. What the invocation spent, per model:
  `input` (uncached only), `cache_read`, `cache_write`, `cache_write_5m`,
  `cache_write_1h`, `output`, `reasoning_output` (part of `output`) and
  `cost_usd`. If a model's token sum overflows, its token fields are zero
  with `usage_unreported: true`. `complete` describes coverage, and when it
  is false `partial_reasons` lists the checks that failed, absent on rows
  recorded before it was (`hrafnar man usage`).
  For claude, the digest's token usage is the main agent's; the ledger also
  counts subagents
- **`maki_sessions_dir`**: maki's sessions directory, when known
- **`agy_dir`**: agy only, the directory agy kept the session under, absent
  when it could not be resolved
- **`transcript_span`**: claude, codex and agy. The part of the session's
  transcript the invocation appended, `path`, `start`, `end` and `sha256`
  (`hrafnar man transcript`); absent when it could not be established
- **`warmth`**: `{"at": EPOCH}`, when the invocation last showed the model
  answering, which is what the idle cutoff for `hrafnar message` counts
  from; `{"at": null}` when it showed none. Absent on older rows, for which
  `epoch_secs` stands in
- **`blocked`**: the provider refused the invocation, as the harness
  itself classified it: `kind` (`auth` or `quota`), `text` (the harness's
  words) and, when the reset is known, `resets_at` (UTC epoch seconds) with
  `basis` (`exact` or `estimated`). An optional `auth_reason` records an
  adapter-established sign-in cause: `missing_login`, `forced_method` or
  `refresh_rejected`. An absent or unknown subtype leaves the cause
  unspecified. The audit log and the launch journal record the same field.
- **`credential`**: `token_command` for a claude session created with the
  global `claude_token_command`, absent for the default login. The audit
  log records it too.
- **`auth_inputs`**: claude only. Which of `CLAUDE_CODE_OAUTH_TOKEN` and
  `ANTHROPIC_API_KEY` `hrafnar` gave the invocation, each as `var` and
  `origin`: `ambient` (from `hrafnar`'s environment), `profile` (the
  profile's `env`) or `token_command` (the command's token, for this
  invocation), with `"empty": true` for a blank value. Names only, never a
  value, and not which credential claude used or the provider refused. `[]`
  when it gave neither; `null` when nothing was started. The audit log and
  the launch journal record the same field
- **`hrafnar_version`**: the `hrafnar` version that wrote the row

Some rows on disk lack the optional fields; a missing field means it wasn't
recorded. A message inherits only the requested settings from a row: the
served model, cost, trust and leftovers are evidence, never settings.

## Querying it

These queries select rows with a null response, and runs at the
`workspace-write` sandbox level, from the default data directory:

```sh
jq 'select(.response == null)' ~/.local/share/hrafnar/sessions.jsonl
jq 'select(.sandbox == "workspace-write")' ~/.local/share/hrafnar/sessions.jsonl
```
