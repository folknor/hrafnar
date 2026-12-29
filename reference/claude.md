# Claude

What Claude Code was observed to do, which the rules in
`src/harness/claude_compat.rs` and `claude_stream.rs` rest on, and the
token retry that spans several modules. maki shares the runner; its own
evidence is in [maki.md](maki.md).

## Turns classify themselves

Every run's stream ends in a result object; when claude wakes the model
after a result, a later one supersedes it. `is_error: true` is never an
answer, whatever else the result says: on Claude Code 2.1.284 an unknown
`--model` came back `subtype: "success"`, `is_error: true`,
`terminal_reason: "api_error"`, `api_error_status: 404`, exit 1. That failed
launch still had a session: the result named its id and the transcript was
on disk. The converse is not relied on: `is_error: false` counts as an
answer only when `subtype` and `terminal_reason`, where present, say
`success` and `completed`, since nothing observed shows claude flagging a
turn cut off at a limit as an error.

The `init` event arrives within half a second of launch, and claude writes
the session's transcript to `~/.claude/projects/` by then. That is why a run
that dies after `init` keeps its session id.

## Background work

Probed on Claude Code 2.1.353 with `scripts/claude_background_probe.py`,
background tasks left on:

- A command the main conversation put in the background is waited for. The
  model ended its turn with a successful result, claude stayed until the
  60-second command finished, woke the model, and printed a second result
  (`bg-bash-walkaway`, `bg-bash-natural`).
- A `SIGINT` in that wait killed the command and ended claude with exit 0 and
  `system` events only, no further result (`bg-bash-walkaway --signal=INT
  --after-result`). The stream's last result is then the interim reply, a
  success, and nothing in it says that claude was interrupted.
- While a background subagent runs, claude holds the finished turn's result
  back. A `SIGINT` then printed it, still a success, and ended claude with
  exit 0 (`bg-agent-walkaway --signal=INT`). In the turn the subagent's report
  started, a `SIGINT` printed the held result and then the aborted one
  (`bg-agent-wake --signal=INT`).
- A subagent that put a command in the background and ended its turn was
  started again when the command ended after 4 seconds (`bg-agent-resumed`).
  With a 30-second command, claude killed the command 5 seconds after the
  main conversation's last result and exited 0, with no signal from anyone.
  That last result said it was interim (`bg-agent-parked`).
- A subagent's command that reached its timeout was moved to the background
  and killed when the subagent ended, under a run that exited 0 with a
  successful result (`subagent-timeout BASH_DEFAULT_TIMEOUT_MS=5000`, whose
  prompt tells the subagent not to wait). With the switch below, the subagent
  got `Command timed out after 5s` instead.
- A job the model scheduled with `CronCreate` is not waited for: claude exited
  at its result and dropped it, also with the switch below (`cron-walkaway`).
  Claude's changelog (2.1.292) says a scheduled wakeup is waited for. That was
  not seen: the `ScheduleWakeup` tool is denied in the settings of the host
  probed, and whether the stream shows a pending one is not known.

So a successful result can be a reply the model gave before it knew how its
work ended, interrupted or not. The stream says so in
`background_tasks_changed` events. Claude's embedded schema defines `tasks`
there as all the live background work, sent at every change, and
`waiting_task_ids` as the subagents that will be started again when a command
of theirs ends; the latter emptied in `bg-agent-resumed` and did not in
`bg-agent-parked`. Work in the foreground is not listed. When work ends, the
list changes before the tool result or the `init` of the turn that tells the
model (`bg-bash-stopped`, `bg-bash-walkaway`). `Background` in
`claude_stream.rs` follows that order, so an interim reply is no answer.

`CLAUDE_CODE_DISABLE_BACKGROUND_TASKS=1` removes the `run_in_background`
parameter from the Bash tool. A headless model asked for the Monitor tool
under it found none (`monitor-walkaway`). What follows was probed on 2.1.284.
Bash's default timeout of 2 minutes applies to a foreground command.
Under `dontAsk`, a permission allowlist naming commands (`Bash(python3 *)`)
denied every call that passed its own `timeout` (the probe's model tried
200s), so the default is the limit that binds. With both timeout variables
raised to 20 minutes, a 150-second command ran to completion.

## Refused calls

Probed on Claude Code 2.1.350 (`scripts/claude_refusal_probe.py`), a
`dontAsk` run refused one Bash call prints three records of it:

- a `{"type":"system","subtype":"permission_denied",...}` event with
  `tool_name`, `tool_use_id`, `decision_reason_type` (`mode` for a command
  no rule allows, `subcommandResults` for one a rule's subcommand check
  refused) and a `message` that is a string, not an object
- the call's `tool_result`, whose text is that same message, and so
  differs with the reason
- in the `result` object, a `permission_denials` array of
  `{tool_name, tool_use_id, tool_input}`, the Agent SDK's
  `SDKPermissionDenial`; maki's SDK mode writes the same key in imitation
  (`research/maki/src/sdk_mode.rs`)

`denials_in` reads the array alone: it is the one record whose shape does
not vary with the reason. A claude run whose result lacks the array reports
no denials rather than failing.

## Stopping a run

A claude turn ends cleanly on `SIGINT`. Probed on Claude Code 2.1.284 with a
command running mid-turn, `SIGINT` to claude ended the turn at once, killed
the command, exited 0 and printed a result: `is_error: true`,
`subtype: "error_during_execution"`, `terminal_reason: "aborted_tools"` and
the session id. The session resumed with the model seeing its command as
rejected. `SIGTERM` also left a resumable session but printed nothing
(exit 143), which is why the stop path sends `SIGINT`. A `SIGINT` before
claude installs its handler kills it with nothing printed, so the keeper's
pid is offered for signalling only after `init`.

### Stop hooks

Probed on Claude Code 2.1.358 with the `stop-hook` probes of
`scripts/claude_background_probe.py`. Claude prints the turn's last message,
runs its Stop hooks, and prints the result once they are done. `--print` waits
for one registered with `asyncRewake` too (`stop-hook-async`). That message's
`stop_reason` is null in the stream, as every message's is; the transcript
has `end_turn`. While a hook runs, claude prints a `tool_progress` event with
`heartbeat: true` every 30 seconds.

| what ended the hooks | `terminal_reason` | `result` |
|---|---|---|
| they finished | `completed` | the reply |
| one answered `continue: false` (`stop-hook-ends`) | `stop_hook_prevented` | the reply |
| a `SIGINT` (`stop-hook --signal=INT`) | `stop_hook_prevented` | `""` |

All three say `is_error: false`, `subtype: "success"` and `stop_reason:
"end_turn"`. A hook that exits 2 instead sends the model back to work: its
feedback is a `user` event with `isSynthetic: true`, and one ordinary result
follows the next reply (`stop-hook-blocks`). The `user` event an interrupt
prints has no such mark. `Reply` in `claude_stream.rs` rests on these.

Claude has no session lock of its own: two turns on one idle session both
run. The session's claim (`claims`), taken under the per-session launch
lock, is the only thing that serialises `hrafnar message` calls to a claude
session.

Verified end to end through `hrafnar`:

- a `SIGTERM` to `hrafnar` mid-command ended the turn in 0.2s, recorded it,
  printed the `hrafnar message` command and left nothing running
- `hrafnar interrupt` from a second process did the same
- `hrafnar message` interrupted the turn and resumed it with the new message,
  which the model answered

## Credentials from a Claude Code session

A claude launched from inside a Claude Code session can lack the operator's
credential. Claude Code doesn't pass `CLAUDE_CODE_OAUTH_TOKEN` on: on
2.1.352 a Bash call, a `SessionStart` hook and a stdio MCP server all got an
ordinary variable and one named `PROBE_SECRET_TOKEN` unchanged, and not that
one (`scripts/claude_token_env_probe.py`, which spends no turn). So a claude
started from such a shell falls back to its saved login in
`~/.claude/.credentials.json`. With that file stale (`expiresAt: 0`, refresh
token expired), every such run and a plain `claude -p` failed after 30.0s
with "OAuth session expired and could not be refreshed" (bz hrafnar#10).
Blanking the Claude Code session variables (`CLAUDECODE`,
`CLAUDE_CODE_CHILD_SESSION`, the messaging socket and token) changed
nothing; the missing token was the whole cause.

With both `CLAUDE_CODE_OAUTH_TOKEN` and `ANTHROPIC_API_KEY` set, Claude
Code 2.1.353 sent only `ANTHROPIC_API_KEY` to the Messages endpoint
configured by `ANTHROPIC_BASE_URL`. Each variable sent alone was used in
its own control. Recheck with
`python3 -I scripts/claude_dual_credential_probe.py`, which uses a local
stub and synthetic credentials in fresh homes. The observation covers
that endpoint configuration. Hrafnar's `auth_inputs` records the supplied
variables, and either usable variable still disables token fallback.

On claude 2.1.330 the failed run printed, in order:

1. `system` hook and `init` events
2. one main-agent `assistant` event (`parent_tool_use_id: null`) with
   top-level `error: "authentication_failed"`
3. a `result` with `is_error: true`, `terminal_reason: "api_error"` and no
   API status

`ClaudeMetrics::conclude` reads the credential verdict from the result the
outcome is read from, the stream's last. It is `AuthFailure::BeforeWork` only
in a fully observed stream with no work and no earlier result in it; anything
less is `Unknown`, and is never replayed, because a resend could repeat work.
An auth error no result closes gives no verdict. A refusing result whose
`api_error` is the string `usage_limit_reached` (claude 2.1.353 out of usage,
API status 429) gives none either, whatever auth error came before it: it is
a quota refusal, and a fresh token does not lift a usage limit, so the token
command is never tried for it.

### How the token command is used

This host's `claude_token_command` (`HrafnarConfig::claude_token_command`)
is used on two paths, and the rule for
each is spread over `app::launch`, the session log and the adapter:

- **A fresh run** (`app::launch::claude_auth_retry`) retries on
  `BeforeWork` when the command is configured, the child's effective
  environment has neither tracked credential, teardown was clean and no
  stop was requested.
  The first attempt is settled first: audited, kept out of the sidecar
  because it advanced no session, and given its own handoff naming itself,
  so waiters on its id don't hang behind an unrelated launch. A handoff that
  can't be published stops the retry. The prompt is then relaunched as a new
  session, not resent into the old one, because the failed attempt already
  wrote the prompt to its transcript. That new session is a token-command
  session. The relaunch is journaled before it is admitted and its result
  reported only on evidence it reached claude (`replacement_entry`);
  otherwise the first attempt's refusal stays the result.
- **A message or resume** never replays. Being a token-command session is a
  property of the session, fixed when it is created: every marker of it
  declares it (`credential` on the in-flight marker, `login` for the
  default), and every row records it whatever became of the attempt: a
  first turn ended by `hrafnar message` has no answer, and its row is the
  `run` row the next message reads. `app::message::prepare` reads the
  source from the marker of a turn in flight (which has no row yet), else
  from the `run`
  row, found by kind and bound to harness, host, project and audit id, not
  by timestamp order, which clock skew and the log merge can reorder. It
  fetches the token and checks the harness's launch vetoes before `steer`
  interrupts anything, so a failure costs no turn. Because the source never
  changes, a marker or row that disagrees later (only a mixed-version tree
  can produce one) is refused before signalling or spawning. A first turn
  in flight whose marker an older `hrafnar` wrote declares nothing, and its
  writer drops the source when interrupted; with the command configured and
  no ambient token, the message refuses to signal it. A host-wide
  "needs the token" marker isn't used, because one invocation's failure
  would choose the credential for unrelated later ones, go stale once
  native login is fixed, and race between concurrent runs. An ambient
  `CLAUDE_CODE_OAUTH_TOKEN` still replaces the fetched token, and the
  session keeps its recorded source. Nothing proves claude will accept the
  token: a rejection after the interrupt is reported, never replayed.

### A session of another account

Claude's changelog (2.1.341, "rolling out", and 2.1.348) says `claude -p`
stops before it continues a session of another account or API key. Its docs
give the message as `This session was started with <sign-in>, and this run
would send its history using ...`, and `--allow-account-switch` or
`CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG=1` lets it continue. The stop has not been
seen here: on 2.1.353 a login session resumed with a made-up
`ANTHROPIC_API_KEY`, or a made-up `CLAUDE_CODE_OAUTH_TOKEN`, got an ordinary
401, and the session resumed on the login afterwards. So neither the stop's
output nor its exit status is known.

`hrafnar` passes neither. A message can change the credential without anyone
choosing to, since it carries no profile env and an ambient token comes and
goes, and the stop is what keeps the whole conversation from going to
another organization then.

### Usage and cost

Each `result` event of a `claude -p` stream carries three overlapping
accounts; `scripts/claude_result_usage.sh` prints a live one. `usage` is the
main loop's, `modelUsage` and `total_cost_usd` are the process's, and a
resumed claude restores the session's earlier spend into them, so a
message's row would carry its whole session's cost.
`model_usage_since_last_result` is claude's own count of this process's
usage since its previous result
(or since start), per model, subagents and auxiliary calls included,
restored spend excluded; `result_index` numbers the results. Claude 2.1.337
defines it in its embedded schema, marked internal.

`ClaudeMetrics` builds the row's `usage_ledger` from those deltas alone and
takes claude's `cost_usd` from it; the digest keeps `usage`, labelled as the
main loop's. The ledger is complete only when every result carried a
readable delta, the indexes ran from 0 without a gap or repeat (a repeat is
counted once), the stream was read to its end with no line that could have
been a result left unread and nothing after the last result, and the
termination evidence hrafnar observed shows a clean end: no interrupt
requested, no signal from hrafnar, and an exit confirmed a success. That is
judged from the termination evidence rather than the outcome (an earlier
answer wins the outcome over a later kill): a run cut short can leave
spend after its last result unstated. A stop claude declares itself, such
as a turn limit, is not termination evidence: it ends with a result, whose
delta the stream checks judge. Each failed check is recorded as a
`PartialReason`.

The ledger keeps its own coverage evidence and never reads the auth
reader's: a line whose fields do not fit `ActivityEvent` can still be an
identifiable non-result that hides no delta. The `permission_denied`
event ("Refused calls") is one: its string `message` does not decode as
`ActivityEvent`, yet in fresh runs with denials that exited 0 with an
answer, sampled on one host, the ledger matched claude's own `cost-state`
totals in the transcript exactly. The ledger is decoded apart from every
other field,
and a model entry without its token counters is unreadable, not zero.
`costBasis: "unknown"` marks a model's cost unknown. Cache writes come as a
total and a 5m/1h split, which can fall short of the total when claude did
not classify a write. maki has no delta field; its cost is
`total_cost_usd`, per process.

### Prompt cache TTL

claude reads `CLAUDE_CODE_PROMPT_CACHE_TTL` (`5m`, `1h`) per process, so it
applies to a `--resume` as to a fresh run; `scripts/claude_cache_ttl.sh`
checks that the resulting writes land in the matching `cache_creation`
bucket. A profile's `prompt_cache_ttl` (or that variable in its env, read as
the same setting) becomes `RunSettings::prompt_cache_ttl`, set in the child
env over the profile env and the inherited environment, recorded on the row,
and restored by `InheritedSettings`, since a message carries no profile env.
`FORCE_PROMPT_CACHING_5M=1` outranks the variable: a `1h` turn under it wrote
the 5-minute bucket, and the 1-hour one again with `0` (the same script, on
2.1.353). So a run at `1h` sets it to `0`. That also lifts the force from
subagents, which claude's docs give 5 minutes by default anyway.
The message age gate stays at 55 minutes whatever the TTL; a message to a
5-minute session past five minutes is warned that its prefix may be written
again, not refused.

### Instruction files

A profile's `claudemd` names the files a session reads (`harness::claudemd`).
Claude's own controls cannot express that, as probed on Claude Code 2.1.351
with `scripts/claude_claudemd.sh` and one-off variants of it:

- `claudeMdExcludes` (through `--settings`) drops the excluded file. A file
  it `@`-imports still loaded on 2.1.351, unless excluded by path as well,
  and did not on 2.1.353. Patterns cannot be negated (`!path` changes
  nothing), and a catch-all such as `**/*` also drops what `--add-dir` adds.
- `--add-dir DIR` loads `DIR/CLAUDE.md` only with
  `CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD=1`, and an `@` import in it
  pointing outside the working directory was not followed under `-p`.
- `--setting-sources` is no file filter: `project` alone still loaded
  `~/.claude/CLAUDE.md`.
- `CLAUDE_CODE_DISABLE_CLAUDE_MDS=1` stops every file: the user's, the
  project's and its parents', their imports, `--add-dir` ones, and the
  nested CLAUDE.md claude attaches to a Read below it. `0` leaves discovery
  on. `--append-system-prompt` still reaches the model under `1`.
- Under that `1`, auto memory is half off (2.1.353): the model did not see
  the project's `MEMORY.md`, not even with
  `CLAUDE_CODE_DISABLE_AUTO_MEMORY=0`, but was still told it had a memory
  directory to write to.
  `CLAUDE_CODE_DISABLE_AUTO_MEMORY=1` removed that too. Claude's docs say its
  `0` turns memory on over `autoMemoryEnabled: false`.

So hrafnar sets the switch (`1` with a list, `0` without, so a pinned
session's value never reaches an unpinned launch that inherits its
environment), turns auto memory off with a list and leaves it alone without
one, and passes the assembled files as `--append-system-prompt` on
every launch and resume. Claude reuses its recorded system prompt on a
resume until compaction (`--system-prompt-snapshot`, on by default), so a
resume's re-read text matters only from then. A row records the resolved
paths, and `InheritedSettings` hands them back verbatim
(`ClaudeMd::Recorded`): expanding them again would read a `$` in a path as a
variable.

### The launching Claude Code session

Claude Code puts `CLAUDE_CODE_SESSION_ID` in the environment of the commands
its Bash tool runs (`scripts/claude_code_env_names.sh` lists the `CLAUDE*`
names it sets, never values). `launches::Tags` reads it once at admission.
A nested `hrafnar` is relayed to the outer one and re-run there with the
outer process's environment (`app::brokered`), so every launch in a tree
records the session that started the outermost `hrafnar`, never the claude
worker that relayed it, which is the launch's `parent_run`. A tree started
from a terminal records none, even below a claude worker.

The token is redacted by name in incident bundles like any `*TOKEN*`
variable. The keeper redacts it from every process record it emits, using
the secret-named environment values the child was given or had withheld
(`Harness::withheld_env`), so its orphan log is
covered when `hrafnar` has died. A command line cut part-way through a token
has the trailing fragment redacted when it is at least 8 characters.
