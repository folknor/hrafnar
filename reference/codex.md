# Codex

What codex does that shapes how `hrafnar` drives it: observed behaviour,
measured evidence and upstream facts. The rules themselves, and the reason
for each flag, are on the code in `src/harness/codex.rs` and its modules. The
permission machinery shared across harnesses is in [sandbox.md](sandbox.md).

## Scoping a run inside a shared rollout

A resume appends to the same rollout file as every earlier turn, so each
read of the rollout must know where this run's bytes begin. The runner
measures the rollout's length before spawn and turns it into one `Scope`,
which every reader then uses:

- The watchdog (`harness/codex/watch.rs`) judges only bytes in that scope,
  so a previous turn's answer can't license killing a quiet resume.
- Recovery (`transcript.rs`) salvages an answer only from that scope, so a
  previous turn's answer can't be reported as this run's, which would also
  suppress auto-resume.
- The incident bundle (`harness/codex/forensics.rs`) tails and scans the
  same scope.

A byte offset, not a timestamp, because `hrafnar`'s own clock string is
second-resolution and an answer written in the launch second would pass a
time filter. A fresh run's scope starts at 0, exactly. A resume whose
rollout can't be measured gets `Scope::Untrusted`, which withholds every
answer in it, so nothing is recovered and only the stall timeout ends the
run: scoping it to 0 would admit the whole history, and no recovery beats a
wrong one.

The same scope is why a run can work with less than a reader of the whole
transcript needs. Where part of the search for the rollout failed, a reader
is refused, since the file found may be a stale copy. A run takes it: a
stale copy does not grow, so it yields no answer, and is given no span
(`Located::for_run`, `seal_rollout`). Where there are several files, neither
picks one.

The watchdog's answer is a separate input to recovery. A trailing turn can
clear the rollout's current-turn answer after the watchdog killed on it, so
the runner prefers the exact answer the watchdog saw, and the bundle's
answer flag follows the same evidence.

## Where a rollout is

From codex's source (`rollout/src/compression.rs`,
`thread-store/src/local/archive_thread.rs`), the archive steps also run on
0.179.0:

- `codex archive` moves every rollout of a session, flat, from
  `$CODEX_HOME/sessions/YYYY/MM/DD/` to `$CODEX_HOME/archived_sessions/`,
  keeping the file names. It needs the session's writer lock, so a running
  turn's rollout is never moved. `codex unarchive` moves them back.
- Codex does not resume an archived session: its error names
  `codex unarchive`. So a run searches `sessions/` only, a reader both, and
  `hrafnar message` refuses an archived session before it launches anything
  (`harness::home`).
- Under the feature `local_thread_store_compression`, off by default, codex
  compresses rollouts untouched for a week to `.jsonl.zst`. It publishes the
  compressed file, then removes the plain one. Before it appends again, it
  publishes the plain file, then removes the compressed one. With both on
  disk, the plain one counts. Its readers accept several zstd frames.
- The file name holds the timestamp, the thread id and, after a revert, the
  rollout id, and survives all of these. A recorded span is matched to a
  rollout by that name and then by digest (`transcript::identity`).

## Two ways a run fails

A failed `codex exec --json` run looks the same on stdout either way:
`exit 1`, nothing captured, zero turns. The two causes are:

- **Truncated but completed**: the model wrote a real `final_answer` to the
  rollout, but codex exited non-zero at shutdown and dropped the closing
  stream events and the `-o` file.
- **Mid-turn death**: no `final_answer` was ever written; the turn was cut
  off, typically after a tool call.

`task_complete` fires on aborted turns too, so it can't tell them apart; the
rollout's phase-tagged final answer can. Codex records no reason for either
in the rollout, and never writes its `stream_error` event there. Recovery
salvages the output; it doesn't explain the death, which is why suspicious
runs get an incident bundle with stderr and `RUST_BACKTRACE=1`.

One observed cause of a mid-turn death is auth: codex streams each turn over
a WebSocket, and a `401` on it is a hard error with no HTTP fallback (only a
`426` falls back), leaving stderr full of `401 Unauthorized` on
`wss://api.openai.com/v1/responses`. Forcing HTTP through a duplicate
provider with `supports_websockets` unset does not help on a restricted API
key: it trades the `401` for a `403` on `GET /v1/models` (missing
`api.model.read`). The fix is outside `hrafnar`, a ChatGPT login
(`codex login`) or a key with the missing scopes; `hrafnar` only recovers
and auto-resumes.

A turn codex refuses is not a death. Codex ends it with an `error` and
`turn.failed` pair carrying the same message (content flagged, rate limit,
auth, or a harness error) and exits promptly on its own. Observed on
codex-cli 0.146.0.

The rollout keeps the structure stdout drops. A refused turn closes with
`task_complete` whose `error` holds `message` and `codex_error_info`, and
both `task_started` and `task_complete` carry the turn's `turn_id` and
`root_turn_id` (equal for a top-level turn), as a recorded usage-limit
refusal shows. Stdout's exec event carries the message
alone. So `hrafnar` classifies a usage or auth refusal from that terminal
record (`harness/codex/verdict.rs`), never from stdout text.

A missing login exits 1 before `thread.started`, with nothing on stdout and
`Error: Not logged in. ...` as stderr's first line. That holds only because
`hrafnar` passes the prompt as an explicit `-`: with no prompt argument codex
reads the piped stdin anyway but first prints "Reading prompt from stdin..."
on stderr. A codex process that ends on its own without printing any exec
event or leaving an answer established no turn, and is reported as such.

## Hangs on codex 0.147.0

Codex 0.147.0 can finish a turn and never exit. Two hangs were diagnosed
against sessions that worked on 0.146.0:

- **Stranded completion**: every turn reached `task_complete` with an
  answer, the rollout stopped advancing, and the process hung over 10
  hours with the answer on disk.
- **Mid-turn wedge**: the rollout stopped mid-turn with 25 unified-exec
  background cells running.

The leading upstream explanation for the stranded case is the resume-only
`exclude_turns: true` that `thread_resume_params_from_config` sends from
0.147.0 (openai/codex#35621). After `TurnCompleted`, exec issues an unbounded
`thread/read` with `include_turns: true`
(`maybe_backfill_turn_completed_items`) while its single `select!` loop
isn't draining notifications. With turns excluded at resume, that read
rebuilds the whole thread from the rollout, which fits "resumes hang, fresh
runs don't, small sessions are fine". A
secondary candidate is the synchronous `Drop` of `OtelProvider`, bounded
only for the TUI by openai/codex#37109, with a Statsig metrics exporter on by
default in release builds. Neither is proven. `hrafnar` catches the hang with
the watchdog rather than explaining it.

## The stall timeout

The stall verdict rests on an observed property, not a contract: codex
makes progress every few minutes even while waiting on a long tool call.
Progress is not rollout growth: a request codex retries against a model at
capacity writes a `token_count` refresh every few minutes and nothing else
(observed on 0.175.0, for 26 and 28 minutes), and its retry notice reaches
only exec's stdout, as an `error` event whose `will_retry` flag exec drops.
The evidence, what counts as progress and why the default is safe are on
`harness/codex/watch.rs`. No other harness has a measured cadence, so the
stall branch is off for them.

## Interrupting a run

A running `codex exec` turn can't be spoken to, only ended. Established
from the codex source (checkout at 50fc133d05, installed 0.156.1):

- Exec reads stdin once (`read_prompt_from_stdin`) and runs its app-server
  in-process, with no socket or remote-control endpoint.
- It handles one signal, SIGINT, which it turns into `turn/interrupt`: the
  turn ends `Interrupted` and exec exits 1.
- In-turn steering (`turn/steer`) exists, but only for a client of the
  process that owns the thread, and exec is its own only client.
- No other process can take the thread over. Each live thread holds an
  flock at `$CODEX_HOME/thread-writer-locks/ID.lock`, and `thread/resume`
  elsewhere fails "already has an active writer" until the kernel releases
  it at exit.
- `codex queue` reaches another process's thread only as a new turn after
  the current one ends, and an exec run is a single turn.

So the one lever is to end the turn with SIGINT, then resume. On an npm
install the pid is the node wrapper `codex-cli/bin/codex.js`, which forwards
one SIGINT to the native binary but installs that forwarding only after
spawning it. That is why the marker becomes signal-ready only at codex's
first stdout byte, and why the signal goes to the leader, not the group.

## The sandbox guarantee

The filesystem guarantee a profile advertises has needed four fixed flags,
because ambient operator config could void `--sandbox` twice over. Each
flag's mechanism and measurement is on the line in `run_codex` that passes
it; the facts in short:

- **`approval_policy="never"`**: exec has no policy of its own since 0.174.0
  (openai/codex#63515). A new thread takes the configured one and a resumed
  thread its saved one, so this flag is the only thing that holds `never`.
  Under another policy, codex's `auto_review` reviewer grants write
  escalations: measured on 0.150.1, where exec still defaulted to `never`
  but dropped it for that reviewer, as it did from 0.137.0.
- **`--ignore-rules`**: an execpolicy `allow` rule matching every segment
  of a command runs it with no sandbox at all, at every level, regardless
  of approval policy. Measured on 0.151.0.
- **`--ignore-user-config`**: drops `config.toml` wholesale. It doesn't
  close the rules hole: alone it leaves the command unsandboxed,
  `--ignore-rules` alone sandboxes it.
- **`--skip-git-repo-check`**: codex refuses non-repo directories even when
  trusted (0.149.0), and the flag doesn't touch the sandbox.

Network access is enabled at both sandboxed levels because codex's Linux
seccomp filter for restricted network denies the pathname socket syscalls,
so AF_UNIX sockets are unusable. `read-only` can get that grant only from a
named permissions profile, which `--sandbox` would make inert; the measured
table is on `codex_sandbox_args`, produced by
`scripts/readonly_network_check.py` on 0.151.0.

## What codex passes on of its environment

`scripts/codex_env_probe.py` measures the first three with `codex sandbox`,
which builds a command's environment under the same policy and spends no turn
(0.179.0). The rest, and the order of loading in the third, is read from
source at e9cc1a7d7f.

- A command gets every variable codex has, `CLAUDE_CODE_OAUTH_TOKEN`,
  `OPENAI_API_KEY`, `CODEX_API_KEY` and `CODEX_ACCESS_TOKEN` included. The
  default excludes of `*KEY*`, `*SECRET*` and `*TOKEN*` are off unless
  `shell_environment_policy.ignore_default_excludes=false`.
- `shell_environment_policy.exclude`, or `filters` with the value `exclude`,
  keeps a variable from commands. All `-c` arguments form one config layer,
  and one that holds both forms is a startup error.
- `$CODEX_HOME/.env` is loaded into codex's own environment at startup, so it
  restores what the launcher left out. `--ignore-user-config` is parsed
  later and doesn't stop it.
- A short fixed list, workload identity and internal tokens, is removed
  whatever the policy says (`protocol/src/shell_environment.rs`).
- The policy doesn't cover hooks and `notify`: they get the session's
  environment less that fixed list (`hooks/src/`).
- The shell tool starts a login shell unless the model asks otherwise or
  `allow_login_shell=false`, so a startup file can export a variable again
  after any policy (`core/src/tools/handlers/unified_exec.rs`).

So a variable is kept from a codex session at the launch, not by a `-c`
policy, which would miss hooks and break a profile that uses the other form
(`Harness::withheld_env`).

## Model selection

Codex resolves model and effort as `hrafnar` mirrors them in
`harness::ModelSpec`. Checked against source at 2bc8e7f545 with codex-cli
0.167.0 installed:

- `exec/src/lib.rs` builds `ConfigOverrides.model` from `-m`, and
  `core/src/config/mod.rs` takes `model.or(cfg.model)`, so `-m` beats a raw
  `model` override.
- Effort comes only from `cfg.model_reasoning_effort`, so the last `-c`
  assignment wins.
- `utils/cli/src/config_override.rs` splits a `-c` at the first `=`, trims,
  and parses a TOML value. Only on parse failure does it fall back to the
  literal text with quote characters trimmed.

## What a resume keeps

`codex exec resume` takes what its command line doesn't state from the
session. `scripts/codex_resume_check.py` measures this (0.179.0):

- **Directory and workspace roots**, since 0.172.0: the ones the session last
  had, whatever directory exec is started in, unless `-C` or
  `sandbox_workspace_write.writable_roots` is given. `hrafnar` states both, so
  that a message runs in the recorded project with the roots its row names.
- **Model and effort**, since 0.178.0: the session's, but only when neither is
  stated. An effort alone runs codex's default model, and a model alone its
  default effort.
- **Approval policy**: the session's; see `approval_policy` above.

## Config overrides

`-c` is deprecated since 0.175.0. It still works, for a fixed list of keys
(`utils/cli/src/legacy_fields.rs`): any other is an `unknown configuration
field` error before codex starts. Every key `hrafnar` passes is on the list.
At 0.179.0 there is no flag for the approval policy, a named permissions
profile, workspace network access or the context window.

## Source checkout and diagnostics

`research/codex` is a gitignored checkout of the codex source. When it's
present it's the authority on codex behaviour. The sandbox findings above
came from `protocol/src/protocol.rs` (`SandboxPolicy`),
`config/src/config_toml.rs` and `core/src/config/` (how `sandbox_mode` or
`default_permissions` compiles into a policy) and
`linux-sandbox/src/landlock.rs` (what the seccomp filter denies). Compare
`git log -1` and the newest tag there with `codex --version` before trusting
it: a key in the checkout may not exist in the installed binary.

The source says what should happen; the scripts in `scripts/` measure what
does, against whatever codex is installed:

- `ignore_rules_check.py`: regression check that `--ignore-rules` keeps
  rules from bypassing the sandbox
- `flag_matrix.py`: which isolation flags close the rules hole
- `rules_survey.py`: which command prefixes `~/.codex/rules` exempts
- `rollout_commands.py`: a rollout's commands and outputs, the only
  readable record of a run with reasoning summaries off
- `codex_env_probe.py`: which variables codex hands to a command
- `codex_resume_check.py`: what a resume takes from the session
- `readonly_network_check.py`: what a `read-only` run can do with sockets
  across three ways of selecting the level; it drives `sandbox_probe.py`,
  the witness that runs inside the sandbox
