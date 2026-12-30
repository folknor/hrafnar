# Changelog

Changes that affect how you use `hrafnar`: flags, commands, config format and
output. Each entry says what to do if you relied on the old behaviour.

## Unreleased

- Run `hrafnar transcript ID --json --watch` to follow a session live. Each
  line holds the entries that are new or changed; pass its `continuation` with
  `--expect` to pick up after a lost connection
  (`hrafnar man transcript`).

- A claude turn interrupted, stopped or past its deadline while a Stop hook
  runs keeps the answer it had finished: the run exits 0, and its digest has
  both `captured: true` and `interrupted`. `hrafnar interrupt` and `hrafnar
  message` say where the answer is. If you read `interrupted` as "no answer",
  read `captured` instead.

- A claude run whose Stop hook ends it with `continue: false` succeeds with its
  answer instead of failing as unverified.

- `hrafnar ps` and `hrafnar sessions` show how long ago a turn in flight last
  printed anything, and `ps --json` has it as `last_output_epoch`. `ps --json
  --watch` prints a snapshot when it moves, at most every 15 seconds or so per
  run.

- When a message continues a run whose turn had already answered, the result
  names the run that holds that answer.

- Pass `--launch-spacing-secs N` to a run to change how long it holds the
  host's launch lock after launching, 30 seconds by default. It sets the gap
  before the next queued launch; 0 removes it.

- If a command panics after a signal or an overdue deadline has decided
  its exit status, the launch records that status.

- Before interrupting a maki turn, `hrafnar message` checks for the session
  if the sessions directory has changed. If the check fails, send again
  with the original `XDG_STATE_HOME` and `HOME`.

- `pnpm install` works in a codex or grok `workspace-write` run and leaves no
  store in the project: the run is granted pnpm's lock directory, and told
  its default store through `PNPM_CONFIG_HOME`. That needs pnpm 12. If you
  have a global pnpm `config.yaml`, set `storeDir` in it
  (`hrafnar man writable-roots`).

- Writable roots are derived from the environment the run gets, so a
  profile's `env` now counts.

- A launch no longer prints a line for each writable root. Read them with
  `hrafnar sessions ID`.

- Relayed commands that exit above the platform's signal range keep their
  exit code, including 255, without being classified as signalled.

- `hrafnar ps -C PROJECT` lists what is running in one project, and
  `hrafnar ps --claude-session ID` the launches made from one Claude Code
  session. The text listing shows each launch's Claude Code session.

- With `-H`, a relative `-C` is refused for every command when the current
  directory does not exist on the host. Some commands read it from the
  host's home directory instead.

- Run `hrafnar ps --json --watch` to follow live launches. Each line
  contains the full listing, starting with the current snapshot.

- Claude session rows with an empty usage ledger record `cost_usd` as
  positive zero.

- Run `hrafnar finish` inside a brokered Claude Code tool call to close the
  launch to messages and end successfully after the tool batch. If hrafnar
  could not install the finish hook, the command fails and leaves the
  launch open to messages.

- End an agy run after eight minutes without conversation progress while
  no tool is reported active. The digest reports a stall, and an established
  session can be continued with `hrafnar message --cold`.

- End an agy 1.6.1 turn that stays open after the main conversation records
  an individual quota refusal. The run reports `blocked: quota` and keeps
  its session ID.

- Authentication and quota refusals print one digest on stdout, including
  before the harness starts a turn. Live errors include their causes.
  Follow the next-move advice after
  checking any possible execution or unconfirmed teardown.
- Session, run and launch details show recorded refusals and Claude
  credential inputs. Launch details also show recovery and the selected
  attempt.

- Codex no-turn audit errors include a failed prompt write when one occurred.
  Grok reports stderr through its diagnostic excerpt paths, without copying
  it into errors about missing or unrecognised result objects.
- A reader whose pipe stays open after the harness exits now counts any
  unfinished line as lost evidence. A result that depends on observing
  that line can no longer be treated as fully verified.

- Failed launches retain the keeper's process status and teardown details
  in audit when there is process evidence. Audit errors include causes
  such as a failed prompt write.
- A deadline during teardown preserves a codex refusal already reported
  before the watchdog reaped the process. If the deadline prevents an
  automatic recovery, the command exits 7 once teardown is confirmed.

- A launch declines queued messages when its selected or last run was
  refused by the provider. Waiting senders see the reason even when
  the refusal went only to audit. That case exits 4, or 5 if a message
  interrupted the turn, where it exited 1. `hrafnar interrupt` reports
  the refusal and the interruption separately, and exits 0 on a
  confirmed audit-only refusal.
- Message launches with an invocation now name the reported attempt
  in the seal's `selected` field.

- A claude run whose `claude_token_command` replacement never reached
  claude (a wrapper that failed, a claude that died before its first
  event) now reports the first attempt's auth refusal, exit 8, and says
  whether the replacement may have run, instead of the replacement's error
  and exit 1. A codex auto-resume the provider refused is now the run
  reported, exit 8 or 9, rather than the death before it.
- `sessions --launch --json` gives the seal a `selected` run id, the
  attempt whose result the command reported, and the launch journal
  records each automatic recovery before its replacement starts and what
  became of it.
- `hrafnar message` to a grok turn in flight words its refusal one way,
  "the turn in flight runs on grok, which cannot be interrupted", whether
  it continues, hands over or previews. Match on that if you matched
  "has a grok turn in flight".
- A codex, claude, maki or grok turn that dies with nothing else saying
  why, a codex stall included, keeps its stderr in the digest's `stderr:`
  block, as agy's does, and no longer in the answer text: codex's text is
  just its placeholder, claude's and grok's say only that they ended
  without a result. Read `digest.stderr` if you parsed it out of the
  text. A long `stderr:` excerpt keeps its beginning and its end around
  `...` rather than only its head. An agy or claude answer read past a
  lost line or a failed read of its output is now unverified.
- `hrafnar message ID --dry-run` also previews what the send would refuse
  on the turn in flight. A relay cycle, a run being cleaned up or a claim
  that can't be read now exit 1; a harness that can't be interrupted, or a
  first claude turn of undeclared credential, warns. With `--no-continue`
  the dry run answers as the send would: exit 4 with `not delivered:` when
  no run in flight would take the message (none in flight, a harness that
  can't be interrupted, an older owner, a closed launch), where it exited 0.
  The dry-run broker check no longer clears dead brokers' sockets.
- A run or a `hrafnar message` turn the provider refused, as its harness
  classified it, exits 8 (sign-in) or 9 (usage or plan limits) instead of 1.
  An interrupt keeps 1 and a deadline 7 beside a refusal; a codex refusal
  the stall watchdog reaped afterwards keeps 9. Such a run is never
  auto-resumed, including a codex refusal recorded only on its rollout. `-H`
  and nested commands pass 8 and 9 through. A deadline that ends the claude
  token fallback exits 7; a fallback that failed on its own first keeps 8.
  If you treated any non-zero status other than 3 and 7 as a plain failure,
  add 8 and 9.
- Each claude attempt's session row, audit line and journal entry carry
  `auth_inputs`: which of `CLAUDE_CODE_OAUTH_TOKEN` and `ANTHROPIC_API_KEY`
  it was given and from where (`ambient`, `profile`, `token_command`), by
  name only; `null` when nothing was started. Audit lines now also carry
  `credential`. `ANTHROPIC_API_KEY` is redacted like the token, and on every
  harness the refusal text, a no-turn error and stderr excerpt, and agy's
  quoted error payload are redacted before they are cut. A claude run with
  `ANTHROPIC_API_KEY` set no longer falls back to `claude_token_command`
  when it fails to authenticate; unset it to get the fallback.
- `hrafnar --dry-run` warns on everything else a real run would refuse
  before its harness starts: a `claudemd` entry or file that can't be read,
  `CLAUDE_CONFIG_DIR` set or a non-UTF-8 `HOME` for claude, grok's home that
  can't be located, a model selection the harness can't take, and a
  `nested = "required"` broker that can't start (started and stopped at
  once to find out). It still exits 0.
- `hrafnar message --launch ID --dry-run` answers `not delivered:` with
  exit 4 when the launch's run can't take a message (a grok turn, a run
  from an older `hrafnar`), and exit 1 when it would interrupt a run the
  command runs under, as the real message does; it previewed only the
  project before. A run being recorded is named as such.
- An agy turn that dies with no result and no `AGY_ERROR` line now keeps
  the head of agy's stderr in its digest as an indented `stderr:` block,
  live and in `hrafnar sessions ID`. A turn with a `stopped:` line and no
  other reason (agy's `print_timeout`) is no longer called a death. A
  persisted codex digest prints `task_complete: false` after the usage
  lines, where the live digest puts it.
- A claude run refused for a usage limit now shows `blocked: quota`,
  claude's text, and `resets:` with the exact time claude stated (or
  `unknown`), in place of `turn failed:`, and records the verdict as
  `blocked` on its row and audit entry. A claude credential refusal shows
  `blocked: auth` the same way. The token command is never tried for a
  usage limit. Match on `blocked:` if you parsed `turn failed:` for these.
- agy out of its individual quota is recorded as `blocked` quota, with a
  reset estimated from the duration agy prints; agy or grok refused for a
  missing login is recorded as `blocked` auth. A turn that ran shows the
  `blocked:` line in place of `turn failed:`.
- codex without a login (or with the wrong forced login method) is
  recorded as `blocked` auth, and a turn codex refused on a usage or spend
  limit, or for a rejected login, as `blocked` quota or auth, read from
  codex's own rollout record; neither files an incident. A codex that
  exits before starting a turn is now an error with a no-turn digest, not
  a death with placeholder text. hrafnar now passes the prompt as `-`.
- `hrafnar sessions --run ID` and a bare `hrafnar sessions ID` no longer
  say "no recorded run" when a session-log row naming that run cannot be
  read; they name the line, as for a damaged audit line.
- The skipped-line warning for either log says "unreadable lines", not
  "rows", and a line of the wrong shape "does not match its log's format".
  Match on the new wording if you parse stderr.
- A run whose harness process started but established no turn now
  records a digest beside its `error`: the process's exit and signal,
  `no_turn` (`confirmed` or `unknown`), the head of its stderr, a turn
  count of 0 when no turn is confirmed, and what it left running.
  `hrafnar sessions --run` shows it as no turn, not as a run that died.
- The session-log query for runs without an answer checks `response`,
  so it excludes answers recovered from transcripts.

- `hrafnar --help` explains that an answer recovered from a transcript can
  appear with `captured: false` in the digest.
- `hrafnar sessions ID` and `--run` warn about audit log lines and files
  they could not read, and no longer report a run whose record could not be
  read as not recorded.
- `hrafnar incidents` labels the harness's status `harness-exit=` and
  `harness-signal=` instead of `exit=` and `signal=`.
- New man topics `nested`, `ps`, `signals`, `stall`, `left-running` and
  `profile-errors` take sections that were in `run`, `sessions`,
  `message`, `failures` and `profiles`; those topics point to them.
- `hrafnar message --dry-run` warns when the session's harness is not found
  or not supported, as a run's dry run does, instead of previewing a message
  the real one would refuse. A recorded harness it does not support is a
  warning too, not an error, and it prints `harness:` and `project:` for a
  recorded session as for one still in its first turn.
- `hrafnar message --dry-run` also warns when a claude session created with
  a `claude_token_command` token cannot get one (the command is not
  configured) or its turn in flight contradicts that. The real message now
  refuses the missing command before probing the harness version.
- `hrafnar message --dry-run` warns when a claude session's `claudemd`
  files can no longer be read, or a session that needs nested calls cannot
  start its broker. The real message checks the `claudemd` files before
  probing the harness version.
- The digest's first lines are `harness exit:` and `harness signal:`, not
  `exit:` and `signal:`, so a harness's status (agy's exit 3) no longer
  reads as hrafnar's own. Match on the new prefix; the
  `digest.exit_code` and `digest.signal` keys, in the session log and in
  every `--json` view, are unchanged.
- Over `-H`, a refusal that a harness is not installed, and `list` when one
  is missing, say they searched the PATH an ssh command gets on that host;
  `hrafnar man remote` says harnesses must be on it and where to set it.
- The global config keeps per-host settings in one `[_hosts.HOST]` table:
  `[_projects.HOST]` is now `[_hosts.HOST.projects]`, and
  `[_sandbox.HOST]`'s `writable_roots` moves into `[_hosts.HOST]`. The old
  tables are an error saying where each goes. `claude_token_command` can be
  set per host there, in place of `[_defaults]`'s, and `""` turns it off
  for that host (`hrafnar man claude-token`).
- Host names match lowercased, up to the first dot, in `[_hosts]` keys and
  in every record compared across hosts: `Bygg.example.ts.net` is `bygg`.
  Two `[_hosts]` tables naming one host are an error.
- `-H` naming this host runs the command here, as if `-H` were absent,
  instead of going through ssh (`hrafnar man remote`).

- `-H HOST` runs a command on another host over ssh, which runs, records
  and owns it (`hrafnar man remote`). The same build must be installed
  there. A lost link exits 3 with a launch id and a submission nonce to
  look the run up by; `hrafnar sessions --launch` shows `submission:` and
  `submitted from:` for such a launch. The command runs there without
  `SSH_CONNECTION`, `SSH_CLIENT` and `SSH_TTY`, so agy finds its login.

- `hrafnar --version` (`-V`) prints the version and the build's source
  identity, a hash of every file the binary was built from. Two builds of
  the same source agree on it.

- A SIGHUP, such as a closed terminal, stops `hrafnar` as a SIGTERM does:
  its turns are ended and recorded instead of killed with it. It exits 129.
  Under `nohup` it is still ignored.

- New `[_sandbox]` table: `writable_roots` there is granted to every
  codex, grok or agy `workspace-write` session started from the project,
  whatever its profile. The global config takes it per host, in
  `[_hosts.HOST]` (`hrafnar man config`).

- A codex, grok or agy `workspace-write` run in a project that uses pnpm,
  npm, bun, uv, pip or Go, detected by a lockfile or manifest anywhere in
  the project, is also granted that tool's default store and caches
  (`hrafnar man writable-roots`). Drop any store redirects you added to work
  around it. Agy runs create a missing default store first.
- A writable root that is your home directory or contains it, or that
  exists but does not resolve, is refused.

- `HOME` in a maki or agy entry's `env`, and `XDG_STATE_HOME` in a maki one,
  is an error, as `HOME` is for claude: a message could not find the session.
  Remove it, or run `hrafnar` with it.
- A message to a grok session uses the grok home the session was started
  with, as for codex. Before, one from a profile's `GROK_HOME` was lost.
  Sessions recorded before this still use the sender's.
- A message to a claude or agy session that the sender's `HOME` does not hold
  is refused, naming both directories, before anything is interrupted.
- A codex session you archived, or whose transcript codex compressed, is
  found and read by `hrafnar transcript` and `hrafnar sessions ID`; before,
  it was not found. A message to an archived one is refused with the
  `codex unarchive` command to run.
- A claude run that ends, or is interrupted, while background work it started
  is unfinished or unread has no answer. Its last reply, often "I'll report
  when it's done", is still printed; before, it passed for the answer. This
  needs a profile that turns claude's background tasks back on. Message the
  session to go on.
- `--deadline-secs N` on a run or message makes it stop by itself N seconds
  after it started, waits and nested calls included. It exits with a new
  status, 7, once everything it started is confirmed over, and 3 when that
  can't be confirmed (`hrafnar man deadline`).
- SIGINT or SIGTERM while a run or message reads stdin ends it at once;
  before, it waited for stdin to end or for a second signal.
- A run or message whose nested `hrafnar` commands could not be confirmed
  finished exits 3 and says so above the `runtime:` line, as documented.
  Before, it could exit 0 or 1, and only the next message was refused. So
  does one whose own `hrafnar` failed internally while it ran, or that could
  not confirm its version check or `claude_token_command` over.
- The text of a turn interrupted before it answered no longer says the
  operator did it; the `terminated by hrafnar` line says what did.
- `prompt_cache_ttl = "1h"` holds when `FORCE_PROMPT_CACHING_5M` is set where
  `hrafnar` runs; before, claude wrote 5-minute entries and the run was
  recorded as `1h`. That variable in a claude entry's `env` is an error: set
  `prompt_cache_ttl`.
- A claude entry with a `claudemd` list runs with claude's auto memory off.
  Such a session could save notes about the project without seeing the ones
  already there. `CLAUDE_CODE_DISABLE_AUTO_MEMORY` beside a list is an error.
- agy's minimum is 1.6.0. `hrafnar` passes `--no-server`, so a run never
  works through agy's shared server, and turns agy's self-update off in the
  runs it starts: run `agy update` yourself (`hrafnar man versions`).
- An answer recorded from a claude older than 2.1.352 can lack its beginning,
  or be empty. `hrafnar transcript` has it whole.
- A session-log row that cannot be read no longer passes for one that does
  not exist. `hrafnar message` refuses its session before interrupting
  anything, where it went on from the rows that did read; `transcript` and
  `sessions ID` name the row instead of looking elsewhere or saying there is
  no record. `sessions --usage` and `sessions --json` list what they could
  not read as `unreadable`. Repair or delete the line the refusal names.
- An attempt cut short by an internal failure of `hrafnar` is recorded with
  the prompts it was itself sent, its kind and its harness. A recovery or a
  taken message had null prompts, and each was called a `run`.
- A stderr that nobody reads no longer holds `hrafnar` up: the run is
  recorded, and a signal ends it in the usual time. Before, a full pipe
  stopped it at its next message, SIGTERM included. Unsignalled, it still
  waits at the end for a slow reader, such as a pager.
- A harness starts with no signal ignored, whatever started `hrafnar`: an
  interrupt reaches one launched from a shell's background job. `hrafnar`
  also works when started with SIGCHLD ignored, where every run hung, or
  with SIGINT or SIGTERM blocked.
- A codex session whose transcript is in more than one file, or in one while
  another place could not be searched, is reported as `ambiguous` or
  `unreadable` with the paths, as for claude; `hrafnar transcript` refuses it.
  Before, the first file found was read, which could be a stale copy. Delete
  or move the copy. A session reverted in codex has two files by design.
- A message to a codex session runs in the session's recorded project. Codex
  took the directory the session last ran in when that had changed, except
  with writable roots, and could bring back roots the record did not name.
- A codex digest's usage covers a run that completed several turns; before it
  was `usage: unreported`.
- `stream_error` is gone from the digest and the transcript summary of a
  codex run. It was never true: codex does not record it.
- A claude profile entry that sets `HOME` or `CLAUDE_CONFIG_DIR` in `env` is
  an error when the config is read. `HOME` was accepted before, and the next
  message could not find the session. Remove it; to run claude under another
  home, start `hrafnar` itself with that `HOME`, which must be UTF-8.
- A claude or maki run whose last result `hrafnar` can't read, or that went on
  after its last result without another, fails with `hrafnar failed:`. Before,
  an earlier result was reported as the run's. A refused claude login is
  retried with `claude_token_command` only when no result came before it.
- A grok turn that fails or is killed under way keeps its session ID, usage
  and cost, prints a digest on stdout, and can be messaged. Before, such a
  run printed only an error on stderr and its session was lost. A failure
  before the turn started still prints only the error.
- A grok run that hits `--max-turns` says `stopped: turn_limit`, and one cut
  at the model's output cap `stopped: output_limit`; before, `cancelled` and
  `other`. The folder trust hint appears only where trust can be the cause.
- A grok wake turn that fails under way now decides the run: its reason and
  exit status are reported, and `captured` is false. The text of the turn
  before it is printed below, marked.
- SIGINT or SIGTERM while a run or message waits for the host launch lock
  ends it at once; before, it waited for its turn first. A signalled run or
  message now always prints the error it ended on and exits 128 plus the
  signal number, and `end.exit_code` of its launch says the same instead
  of 1.
- The host launch lock is `/tmp/hrafnar.lock` whatever `TMPDIR` is, so
  launches with different values are spaced too, and one user's lock file no
  longer refuses another's launches.
- The `permission denied` line and `permission_denials` of a maki run count
  calls refused inside maki's `batch`, and the one that ended a
  `code_execution` script; before, only direct calls were. A command that
  fails after printing a saved refusal is no longer counted. The number is a
  lower bound, and `hrafnar man denials` lists what it misses.
- `hrafnar` refuses a harness whose version it does not support, before it
  starts one and, for a message, before it interrupts anything. Supported:
  claude 2.1.352 up to 2.2.0, codex 0.178.0 up to 1.0.0, grok 1.0.40 up to
  2.0.0, agy 1.6.0 up to 2.0.0, maki from 0.7.4. Update or pin a harness
  outside that; there is no override. A wrapper around a harness must pass
  `--version` through. `--dry-run` warns. The refusal is typed in the
  launch's end, and the check is recorded as `harness_version`, beside
  claude's own `reported_version` (`hrafnar man versions`).
- `hrafnar list` shows the installed harnesses with their versions, and
  `hrafnar list --json` prints the harnesses, archetypes, profiles and
  projects of this host as one object.
- `claude_token_command` runs contained: what it leaves running when it ends
  or times out is ended, a daemon it started included, and it can no longer
  prompt on the terminal. Start a password agent yourself if the command
  relied on starting one.
- A run finds its harness on the `PATH` its profile's `env` sets, if it sets
  one. Before, a harness only there was called not installed.
- An incident bundle's `codex_version` holds the version alone, the one the
  run was admitted on, instead of everything `codex --version` printed.
- A claude run's `CLAUDE_CODE_OAUTH_TOKEN` is removed from its answer,
  errors, refused calls and records wherever it came from: before, only a
  `claude_token_command` token was, not an inherited one or one from the
  profile's `env`. `hrafnar man claude-token` says what is not searched.
- A `CLAUDE_CODE_OAUTH_TOKEN` in `hrafnar`'s own environment goes to claude
  alone: codex, grok, maki and agy sessions, and so their commands, no longer
  get it. A claude started through a nested `hrafnar` that reaches the
  launching one still does. If an agent on another harness runs `claude`
  itself on that token, set it in that profile entry's `env`; messages to the
  session then run without it. The new topic `hrafnar man claude-token` says
  what can still bring the token in.
- An incident bundle's replay command also unsets what `hrafnar` withheld,
  listed as `removed_env` in its `meta.json`, and runs in a subshell.
- `claudemd`, the recorded instruction file paths, is in the JSON of
  `hrafnar sessions` (a listing, a session, `--run` and `--launch`).
- `hrafnar transcript` reads agy sessions, and `hrafnar sessions ID` and the
  launch views show where their transcript is. agy records no call ids, so
  an agy `call_id` is inferred from position and marked `call_id_inferred`;
  a failed or cut step carries its `status` and `error`. Runs recorded
  before this have no `run_id` on their entries. The errors for a transcript
  that cannot be found are reworded, the same for every harness.
- New profile setting `nested = "required"`, beside `comment`: a run of
  the profile whose nested-call socket cannot start fails with the cause
  and exit 1 before its harness starts, and so does any message that
  could continue its session itself. Without it a run still warns and runs on,
  now also when it has no absolute data directory to serve from.
  Such a refusal is typed in its launch's end: `hrafnar sessions --launch
  ID --json` shows `end.refusal.reason` as
  `required_nested_broker_unavailable`, with `detail`
  `socket_path_too_long` when that is the cause. The exit status stays 1.
- Session-log rows written before the rename, which carry `review_version`,
  are read again instead of skipped with a warning on every command.
- New claude profile setting `claudemd`: a list of instruction files the
  session reads in place of the CLAUDE.md files claude finds itself, with
  their `@` imports; `[]` reads none. Relative paths are relative to the
  project the run targets. Messages read the recorded files again.
  `hrafnar` now sets `CLAUDE_CODE_DISABLE_CLAUDE_MDS` on every claude
  launch, `0` without the setting, and a claude entry's `env` may no longer
  set it: write `claudemd = []` instead.
- A fresh claude run whose own login is refused and is relaunched with the
  `claude_token_command` token no longer announces the recovery: the
  "attempting recovery" and "replacement claude started" lines are gone.
- `hrafnar ps` lists what is running on this host now, across projects:
  each run or message still going, with its turn state, sessions, project,
  harness, profile, launch id and labels, including runs queued behind the
  host launch lock or not yet given a session. `--json` and `--label`
  select as described in `hrafnar man sessions`. `ps` is now a reserved
  archetype name: rename an archetype called `ps`.
- `hrafnar interrupt` on a session with nothing in flight points at
  `hrafnar ps` instead of `hrafnar sessions --all`.
- A refused tool call no longer makes a claude run's spend partial:
  claude's `permission_denied` event hides no usage.
- A partial usage ledger says why: `partial_reasons` in the session row and
  JSON, and `(partial: ...)` on the spend line of `hrafnar sessions ID`.
- Unreadable session-log rows produce one warning per log file, with the
  count, the first and last line and why the first did not read, instead
  of one line per row; it repeats only if the file changes between reads.
  The end-of-turn check for a waiting message does not warn.
- Per-model token counts that overflow are reported as unreported in
  session ledgers and usage reports. Reported cost remains available.
- A claude result with the maximum result index leaves the digest's turns
  and usage unreported without aborting the ledger read.
- A ledgerless codex attempt's usage line reads `reported session total`:
  the figure is what codex reported, which can omit spend after a
  context-window counter reset.

- A grok digest's input tokens include grok's cache writes, and a grok
  result that marks its usage incomplete prints `usage: unreported`.
- A digest prints `usage: unreported` if summing its token counters overflows.
- A digest's usage is exact or `usage: unreported`, never a partial sum or
  zeros standing in for a figure nobody reported. Newly unreported: a grok
  result without readable `usage` or `numTurns` (the count becomes
  `turns: unreported`), a grok run whose wake-up turn failed, a claude or
  maki run where any result lacked readable usage or the stream was not read
  whole, a codex run whose `turn.completed` had no readable usage, and
  a failed run printed without a digest, which used to show zeros.
- A codex digest's usage is read from every line of codex's stdout, not the
  captured head, and is `usage: unreported` unless the stream was read to
  its end with nothing skipped or unreadable, codex exited 0, and a
  turn completed with no turn work after the last one.
- `--help` and `hrafnar man limits` say hrafnar sets no command deadline in
  codex, grok, maki and agy, rather than that each sets its own, and
  `man limits` states agy's behaviour: no hard limit, a long command is
  backgrounded and the headless run waits for it.
- The digest prints its turn count whenever the count is known, even when
  usage is unreported (an agy turn cut short on a resumed conversation,
  a codex run with no completed turn), and records an unknown count as
  `turns: null`. A claude or maki result without a readable `num_turns`
  now makes the count unknown rather than a subtotal.
- An interrupted agy run on a fresh conversation now reports its token
  usage instead of `usage: unreported`. An agy turn agy did not finish on
  a resumed conversation now reports usage unreported, where it could
  report only the responses that finished.
- `--help` and `hrafnar man run` now say when a digest is printed (always,
  except a grok run's clean answer), and that a nested `hrafnar` call from
  an agy session without `sandbox` can fail to reach its launcher. The
  `sessions --usage` header names agy among the harnesses left out.
- New harness `agy`, Google's Antigravity CLI. An `agy` profile entry takes
  `model` (`gemini-4-neon-low`, `-medium` or `-high`; `gemini-4-neon-low`
  when omitted), `env`, `sandbox` (`workspace-write` or
  `danger-full-access`; agy's own settings when omitted) and
  `writable_roots` with `workspace-write`, and refuses `effort` and
  `config`. A turn agy cuts short on a permission denial is continued,
  telling the model not to retry the refused call, at most five times per
  run; the denials and the count show on the digest
  (`denial_continuations` in the session log) and prefix the answer.
  `hrafnar interrupt`, `hrafnar message` and a signalled `hrafnar` end a
  running agy turn as they do a codex, claude or maki one. An agy session
  is continued only within 4 minutes of its last model output, its
  measured cache lifetime; pass `--cold` past that. agy's
  `workspace-write` confines its file tools to the project and the
  writable roots, and its shell to those plus `/tmp` and the paths agy's
  sandbox opens on its own; an out-of-root file write or a command asking
  to leave the sandbox is denied unless an agy allow rule of your own
  matches it, and a `git commit` signed with an SSH key under `~/.ssh`
  fails inside it, the key being hidden. It also opens `hrafnar`'s socket
  directory, so a nested `hrafnar` call from agy's shell works.
- The interrupted and stalled hints say the continuation window counts
  from the session's last model output.

## 0.1.0

Initial release.
