# Changelog

Changes that affect how you use `hrafnar`: flags, commands, config format and
output. Each entry says what to do if you relied on the old behaviour.

## Unreleased

### Changed

- **`hrafnar message --no-continue` and `--launch` refuse a stopping or
  message-capped run before interrupting it.** A run whose `hrafnar` is
  stopping, or has taken as many messages as one takes, now answers exit 4
  with nothing interrupted, where it used to cost the turn and exit 5.
  `--launch` answers the same for every later message to that launch. A stop
  that lands after the message was handed over may still exit 5. A refusal
  after `hrafnar message` interrupted a turn now says so on every path,
  including the wait for another launch's claim, and says the turn may have
  been interrupted when the interrupt's outcome never came. A session hidden
  by an unreadable in-flight marker is refused naming the marker instead of
  asking for a retry. Nothing to change on your side.
- **A run in flight no longer continues a session past its continuation limit
  with a message.** A run, including one `hrafnar message` started, takes a
  message sent to it only while the session is within the limit, judged with
  the turn it just ended. Otherwise the sender decides: it refuses, or with
  `--cold` continues the session itself and says so; under `--no-continue` or
  `--launch` the message is not delivered (exit 4, or 5 when the turn was
  recorded interrupted). When `hrafnar message` interrupted a turn and then
  refuses to continue the session, for instance past the continuation limit,
  the refusal now says the turn was interrupted and nothing was sent.

- **An in-flight marker that cannot be read no longer makes its session look
  idle.** `hrafnar message` and `hrafnar interrupt` to that session now refuse
  with exit 1 instead of treating it as having no run in flight, and
  `hrafnar sessions` lists the file under `[unreadable]`. `hrafnar interrupt`
  names the file and the error; restore access to it, or remove it once the
  session's last run and its teardown have finished.
- **Help and the new `hrafnar man limits` state the command time limits.**
  The old advice to launch `hrafnar` with the largest timeout applies to
  your own session only. Inside a claude session `hrafnar` launched, one
  command, a nested `hrafnar` call included, is killed after 20 minutes, in
  the foreground, with no way for the agent to ask for longer.
  `hrafnar man limits` gives each harness's limit and how a profile raises
  claude's.
- **A codex run stuck retrying is stopped by the stall timeout.** Codex
  retrying a model at capacity, a rate limit or a dropped connection no longer
  counts as progress, so such a run ends after `stall_timeout_secs` (15 minutes
  by default) instead of holding its caller for as long as codex retries. A
  run whose transcript can't be found or read is now bounded too. The digest
  says `no progress for` where it said `rollout silent for`, and
  `terminated_by_hrafnar` reads `stall timeout (Ns without progress)`. If you
  rely on a codex run outlasting a long capacity wait, raise
  `stall_timeout_secs` (`hrafnar man failures`).
- **A retry notice is no longer a turn failure.** codex's `Reconnecting...
  N/M (...)` notices used to be recorded as `turn failed`, even on runs that
  recovered and answered, and stopped the one auto-resume. They are now
  `last retry notice:` in the digest of a run with no answer, `retry_notice`
  in every row that saw one, and on `hrafnar sessions` under a turn in flight.
  A stalled run's output ends with how to continue it, and a run whose
  auto-resume also ended without an answer says so above the reported text.

### Added

- **`hrafnar message --launch LAUNCH` delivers to a launch's run.** Address a
  message by the launch id you gave a run with `--launch-id`, rather than by
  a session that may since have passed to another launch. Only that launch's
  run takes it; the sender never continues a session. It exits 4 or 5 when
  the message is not delivered, the launch having ended included, and the new
  exit 6 when the launch has no run to take it yet. `--no-continue` and
  `--launch` are described in the new `hrafnar man deliver`.
- **`hrafnar message --no-continue` delivers only to the run in flight.**
  Where `hrafnar message` would continue the session itself, in your
  environment, it exits 4 instead, or 5 when the turn it interrupted did not
  take the message. Use it when the session belongs to another job.
  `hrafnar message` now exits 1 when it cannot tell whether the run in flight
  took a message, rather than possibly running it twice. The cold-session
  rules moved from `hrafnar man message` to `hrafnar man cold`.
- **`hrafnar message --cold` continues a session past its continuation
  limit.** A long run cut short by a usage limit, an outage or a reboot can
  now be continued hours later instead of being lost; the message says how
  cold the session is before sending. Without the flag the limit still
  refuses, as before.
- **`context_window` on claude and codex profile entries.** A token count,
  such as `context_window = 400000`: how full the conversation may get before
  the harness compacts it. `hrafnar` sets it on the run and on every message
  to the session, records it, and shows it in `hrafnar list --all`. Claude
  takes at least 100000. Unset, nothing changes: each harness runs on its
  environment or its own default, which for claude Anthropic retunes over
  time (`hrafnar man profiles`).

- **`hrafnar transcript` reads a session whose first turn is in flight.**
  A claude or codex run's first turn has no record until it ends; the
  transcript is now found where that run keeps it, instead of failing as a
  claude session hrafnar never saw. Its entries carry no run until its record
  is written (`hrafnar man transcript`).

- **`hrafnar transcript --agents` shows each subagent's model and whether it
  finished**, as claude's sidecar records them, in `model` and `finished`
  (also on an `--agent` page's `agent`). Each is null when the sidecar does
  not state it; a null `finished` is unknown, not unfinished.
- **`hrafnar transcript --agent` and `--agents` read a session whose main
  transcript is gone.** The session is found by its surviving subagent
  directory; `--agents` then reports the missing main file and leaves the
  parents only it could show `unknown` (`hrafnar man transcript`).
- **Every invocation records when it began.** `started_epoch` is on each
  attempt in `hrafnar sessions --launch ID --json`, on `--run`, the session
  view's invocations, the listing and the session log: after any wait for
  the launch lock, so a recovery or a claude token retry has its own start
  rather than its launch's (`hrafnar man tree`).
- **Launches record which Claude Code agent sent them.** `hrafnar hook
  claude-pretooluse`, run as Claude Code's `PreToolUse` hook on Bash,
  records the calling agent against each `--launch-id` a command names; the
  launch's `caller` is then the main conversation, a subagent by its
  `agent_id`, or ambiguous. It appears on the launch, every row it writes,
  the listing and the run and session views. `hrafnar` installs the hook
  itself: on the command line of every claude session it starts, and in
  your Claude Code user settings on a launch from a session you started,
  saying so on stderr. Give every Bash call a fresh `--launch-id`; a launch
  without one has no caller (`hrafnar man tree`).
- **The `hrafnar sessions --json` listing carries each row's spend.** Every
  listed invocation has its `usage_ledger`, null when none was recorded, so
  one read gives membership and spend, rows without a `run_id` included. A
  per-run `--run` lookup is no longer needed to cost a listing
  (`hrafnar man tree`).
- **Launch trees show what each attempt spent.** In `hrafnar sessions
  --launch ID --json` every attempt carries its `usage_ledger`, null when
  none was recorded. The text view prints that ledger instead of the digest
  tokens, which for codex are the whole session's total; read per-attempt
  codex spend from the ledger, not the digest (`hrafnar man tree`).
- **`hrafnar transcript` reads claude subagents.** `--agents` lists a
  session's subagent streams with the tool call claude records as starting
  each and the stream seen holding that call; `--agent AGENT` pages one of
  them. A
  continuation is now bound to its session and stream, so a token printed
  before this change no longer matches: read again from `--from 0`
  (`hrafnar man transcript`).
- **`HRAFNAR_CONFIG_FILE` pins every command to one config file.** Set to
  an absolute path, that file is the whole config and its directory the
  project: no `.hrafnar.toml` discovery, no global config, no `-C`, no
  `init`, and `hrafnar message` continues only that project's sessions.
  Nested calls inherit the pin. Use it to fix which profiles, and so which
  models, a tree of agents can choose (`hrafnar man projects`).
- **A message to a run in flight is continued by that run.** `hrafnar
  message` still interrupts the turn, but the `hrafnar` running the session
  now resumes it with the message itself, in its own environment, and
  reports that answer, labelled, with its exit status, instead of exiting 1.
  `hrafnar message` prints `delivered:` and exits 0 as soon as the message
  is taken, without waiting for the turn. If you read the continued turn's
  answer from `hrafnar message`'s output, read it from the interrupted
  run's output instead (`hrafnar man message`).
- **`hrafnar` works from inside a session.** A session `hrafnar` launched
  can run any `hrafnar` command, on any turn: the outer `hrafnar` runs it
  outside the session's sandbox, exactly as typed, on the call's own stdin,
  stdout and stderr, so its output reaches the session while it runs, and a
  SIGINT or SIGTERM sent to it reaches the command as on a direct call
  (`hrafnar man run`). A session can't message or interrupt its own turn,
  or the turn of a session that started it; such a command is refused.
- **A session is continued only once its last run is confirmed over.**
  `hrafnar message` refuses a session until the `hrafnar` that last ran it
  has confirmed that everything the run started was torn down, every
  `hrafnar` command it ran finished, and its records were written. A session
  that never got that confirmation, because something survived, a nested
  command was not confirmed finished, a record failed, or its `hrafnar`
  panicked or was killed, stays refused, naming a file to remove once you
  have checked nothing of it is still running. A run's output and
  `hrafnar interrupt` say so in place of the continuation command
  (`hrafnar man message`). After a first SIGINT or SIGTERM, `hrafnar` ends
  its turns and then finishes the command; a second signal exits at once.
- **Nested runs know their parent.** Every recorded invocation carries a
  `run_id`, and one started from inside a session carries the `parent_run`
  of the invocation that ran it, in the session log and the audit log.
  `hrafnar sessions ID` shows a session's parent and the nested runs it
  started; `--run RUN_ID` shows one invocation, including one that never
  got a session; `--json` prints either as one JSON object
  (`hrafnar man tree`).
- **Launches you can name.** Every run and message is a launch: name it
  with `--launch-id ID`, or read the minted id from the first stderr line,
  `launch: ID`. `hrafnar sessions --launch ID` shows every invocation that
  launch made, an automatic recovery or token retry included, what became
  of each, and the launches they relayed, recursively, with `complete`
  once nothing more can join the tree; `--json` prints it as one object
  (`hrafnar man tree`). Rows carry their `launch`, and the session and run
  JSON views now include `served_model`.
- **Claude runs record their digest and transcript.** A claude run now
  records exit, capture, turns and usage on every turn, a clean answer
  included, and prints them above the answer as codex runs do. Its row
  saves the claude config directory, and `hrafnar sessions ID` shows the
  transcript path. A run that never reported its totals shows
  `usage: unreported` and records `usage_unreported` instead of zeros.

- **Claude spend, per invocation and per profile.** Every claude row
  records a `usage_ledger`: what that invocation spent per model, cache
  writes split into the 5-minute and 1-hour cache, and reported cost.
  `hrafnar sessions --usage [--since 7d] [--all] [--json]` sums it per
  profile and model, a message counting toward the profile its session was
  started under. `hrafnar sessions ID` shows each invocation's spend.

- **`prompt_cache_ttl` on claude profile entries**, `"5m"` or `"1h"`. It is
  set for the run and for every message to the session, over the message's
  own environment, and recorded on each row. A profile that set
  `env.CLAUDE_CODE_PROMPT_CACHE_TTL` to one of those values gets the same,
  so its messages no longer revert; setting both is refused.

- **Labels and the launching Claude Code session.** `--label KEY=VALUE`
  tags a run or a message, and every row records the Claude Code session
  that started its `hrafnar` tree. `hrafnar sessions --label` and
  `--claude-session` select by them, and `--usage --by label:KEY` groups
  spend by a label, an untagged helper counting under the worker that
  started it and a message under the session it continues
  (`hrafnar man usage`).

- **`hrafnar transcript ID` prints a session's transcript as decoded
  entries**: user and assistant text, reasoning, every tool call with its
  arguments and every result, numbered in order, with injected instructions
  marked `context`. Each entry names the run that appended it, from the part
  of the file every claude and codex invocation now records
  (`transcript_span`) and that is checked on every read. Pages are held to
  the same bytes with `--expect`. Claude sessions `hrafnar` did not start
  are served too (`hrafnar man transcript`). `transcript` is now a reserved
  word: rename a profile or archetype of that name.
- **Codex spend, per invocation.** Every codex row now records a
  `usage_ledger`, from the per-response usage codex writes into its
  rollout, checked against codex's running totals. `hrafnar sessions
  --usage` counts codex invocations beside claude's, and `hrafnar sessions
  ID` shows each codex invocation's spend (`hrafnar man usage`).
- **Prompts in the session and run JSON.** Each invocation in
  `hrafnar sessions ID --json`, and `--run RUN_ID --json`, carries a
  preview of its `operator_prompt` and `assembled_prompt`, with the full
  length; a session carries `opened`, its opening brief. The run JSON also
  carries `usage_ledger` (`hrafnar man tree`).
- **`hrafnar sessions --json` lists invocations.** Without an ID it prints
  every recorded invocation in scope, oldest first, each with its run,
  session, launch, parent and effective labels; `--label` and
  `--claude-session` select invocations, and `--limit` keeps the most recent
  (`hrafnar man tree`).

### Changed

- **Session rows record harness homes and transcript spans exactly.** A
  `codex_home`, `claude_config_dir` or `transcript_span.path` that is not
  UTF-8 is stored as `{"unix_bytes": "<hex>"}` instead of a lossy spelling
  that could name a different file; UTF-8 paths are stored as before. Older
  `hrafnar` versions skip such rows. A claude launch or message whose `HOME`
  is not UTF-8 is refused, since claude cannot represent it, and a codex
  session saved under a non-UTF-8 home is continued only when that home is
  codex's default. A non-UTF-8 `CODEX_HOME` is ignored when locating codex
  transcripts, as codex ignores it.
- **A claude transcript seen beside a search that could not finish is no
  longer `found`.** One copy seen while a project or config directory could
  not be searched or resolved is `unreadable` in `hrafnar sessions ID` and
  the launch view, their JSON `paths` holding the copy seen, and
  `hrafnar transcript ID` refuses it with an error naming the copy and the
  failures, as `--agent` now does too. A failed project no longer hides
  copies past it. A launch view's `transcript` is located over the whole
  session log, as `hrafnar sessions ID` locates it, and is null for a
  session with no row there. If you read `found` as settled while an old
  config directory was unreadable, fix or remove that directory.
- **`hrafnar sessions --usage` splits each group by harness, then model.**
  The JSON report's groups now hold `harnesses`, each with its counts and
  `models`, where they held the counts and `models` directly. Read the
  claude figures under `harnesses.claude`.
- **A codex digest's token figures are the session's running total**, as
  codex reports them, no longer a sum over the invocation's turns. They
  include every earlier invocation of the session; the invocation's own
  figures are its `usage_ledger`.
- **A message taken over by the running `hrafnar` records its own text as
  its `operator_prompt`**, not the launch's original brief.

- **A refused cold session is described as past the continuation limit**,
  sized to the harness's default prompt cache lifetime. A message to a
  claude session on a 5-minute cache says when its prefix may be written
  again.
- **A claude row's `cost_usd` is that invocation's own spend.** It was
  claude's `total_cost_usd`, which on a message includes everything the
  session spent before it. Older rows keep the old figure; `--usage` leaves
  them out of its totals and counts them as without a ledger.
- **A claude launch with `CLAUDE_CONFIG_DIR` set is refused**, whether the
  profile's `env` or `hrafnar`'s own environment sets it: a later
  `hrafnar message` could not find the session. Unset it.
- **A message to a session created with a `claude_token_command` token
  keeps it**, including a message that interrupts that session's first
  turn, which previously resumed without the token and failed to
  authenticate. The token, the harness on `PATH` and its launch vetoes are
  checked before a turn in flight is interrupted; a failure interrupts and
  sends nothing. Rows of such a session record `credential: token_command`
  on every turn.
- **`hrafnar message` given a launch id** says it is one, and names the
  session that launch recorded, rather than reporting no record.
- **A claude auth retry no longer waits about 30s on its own launch lock.**
  The retry waited out the failed first attempt's lock spacing and printed
  it as `Lock acquired after 29.4s`. The first attempt's hold is now
  released before the retry, so any wait it prints is on other launches.
  The lock lines read `Waiting for the hrafnar launch lock` and `Acquired
  the hrafnar launch lock after waiting Xs`, and a recoverable login
  failure is printed as routine recovery rather than as a bare error.
- **A closed or failing stdout no longer panics.** `hrafnar sessions | head`
  and the like exit with the command's own status. A stdout that fails
  outright, a full disk say, turns a success into exit 1, and the launch is
  sealed with that status; the run itself was recorded, so read it with
  `hrafnar sessions ID` rather than sending it again.
- **A digest says why a turn stopped, in one vocabulary.** A turn that ended
  without an answer for a reason its harness gave in a field prints
  `stopped: turn_limit (max_turns)`: one of `turn_limit`, `output_limit`,
  `context_limit`, `cancelled` or `other`, then the harness's own word. Rows
  carry it as `digest.stopped` and `digest.stopped_raw`. Branch on it rather
  than on the `turn failed` text (`hrafnar man failures`).
- **A claude turn cut off at its turn limit is no longer an answer.** A
  result with `is_error: false` but a `terminal_reason` other than
  `completed`, or a `subtype` other than `success`, passed as an answer and
  exited 0. It now exits 1 with `stopped: turn_limit` when the limit is
  named, or as a result `hrafnar` could not classify otherwise.
- **A codex auto-resume that stops on a limit is the run reported**, not the
  unexplained death before it.
- **A session's cold-cache clock moves only on evidence the model answered.**
  It used to move whenever a turn ran, so a resume that died before reaching
  the model made a cold session look warm. Each row now records `warmth`, the
  last time its turn showed the model responding, and `hrafnar message` ages
  the session from the latest one. A session with no such evidence at all is
  aged from when it was opened, with a warning (`hrafnar man message`).
  `hrafnar sessions ID` shows it as `last model evidence`.

### Renamed

- **`review` is now `hrafnar`.** The binary, the project file
  (`.review.toml` to `.hrafnar.toml`), the global config
  (`~/.config/review/` to `~/.config/hrafnar/`), the data directory
  (`~/.local/share/review/` to `~/.local/share/hrafnar/`), the host launch
  lock and the generated `review-ws-*` and `review-read-only` harness
  profiles all take the new name. A project's `.review.toml` is still read
  in place of `.hrafnar.toml`. A directory holding both is an error. Move
  the global config and data directories yourself: the old paths are not
  read. Record fields `review_version`,
  `terminated_by_review` and `review_error` are now `hrafnar_version`,
  `terminated_by_hrafnar` and `hrafnar_error`. Rows written under the old
  names still parse, but update any `jq` queries that use them.

### Removed

- **Fan-out.** A run starts one session on one harness. `-a` takes one
  archetype, so a comma-separated list, `-a all` and `[_groups]` groups are
  gone; a `[_groups]` table is a load error. For several opinions, start
  several `review` calls with the same stdin.
- **`--stagger`.** Runs on one host are spaced by a fixed 30s through the
  host launch lock, released early when a run ends sooner.
- **`--provider`.** It is refused with an error pointing at `-p` and
  `--harness`.
- **Legacy host-scoped profile tables** (`[HOST.HARNESS.NAME]`) and
  **harness-scoped tables** (`[HARNESS.NAME]`). Both are load errors. Move
  the settings to `[profiles.NAME.HARNESS]`.
- **`[_defaults].providers` and `[_defaults].provider`.** Both are load
  errors. Use `[_defaults].profile` and `[_defaults].prefer`.
- **Profile shadowing.** A project config can no longer redefine a profile
  the global config defines; that is a load error naming both files. Give
  the project's profile its own name.
- **`all` as a reserved archetype name.** An archetype may now be named
  `all`.

### Changed

- **Profiles are tiers keyed by harness.** `[profiles.NAME]` holds an
  optional `comment` and one entry per harness (`codex`, `claude`, `grok`,
  `maki`), each with that harness's model, effort, sandbox, env, config and
  writable roots. An empty entry runs that harness on its defaults. The old
  `provider = "..."` key is refused; move the settings under
  `[profiles.NAME.HARNESS]`.
- **The harness for a run** comes from `--harness`, else the first harness in
  `[_defaults].prefer` that the profile defines and this host has installed,
  else the profile's only installed entry. Every run needs a profile: `-p`
  or `[_defaults].profile`.
- **`review config` is `review list`** (alias `ls`). By default it shows the
  archetypes and the profiles whose harness is installed, with the harness a
  plain `-p NAME` would pick starred. `review list --all` shows the full
  resolved config with sources; `review list --projects` the `-C` registry.
  `review config` still works as a warning alias of `review list --all`.
- **"Provider" is now "harness"** in output and messages: the program
  `review` drives (claude, codex, grok, maki). `review message` prints
  `harness: NAME (from the session record)`, and `review list --all` lists
  `harnesses:`. Stored session, audit and incident rows keep the keys
  `provider` and `provider_sandbox`, so existing logs and `jq` queries keep
  working.
- **Exit status** describes one run: `1` when the run produced no answer,
  `3` when something it started was left running.

### Added

- `--harness NAME` to run a specific harness entry of the profile.
- `[_defaults].prefer`, an ordered list of preferred harnesses.
- A `permission denied:` digest line for claude and maki runs, with the
  number of tool calls the permission gate refused and the first few named.
  Such a run now prints a digest even beside a clean answer, and its row
  records `digest.permission_denials` and `digest.denied`. The answer and
  exit status are unchanged; check the line before trusting an answer that
  needed the refused calls.
