# agy

agy is Google's Antigravity CLI, a closed Go binary: every fact here comes
from `agy --help`, `agy changelog`, or a probe on `gemini-4-neon-low`, of
agy 1.5.32 where no other version is named. The adapter's own rules are in
the module doc of `harness::agy`; this page holds the agy facts they
rest on, each with the probe that re-tests it. Re-run the
probes after an agy upgrade:

- `scripts/agy-probe.py`: one invocation on hrafnar's transport, with
  further lines, raw lines, a padded prompt, a resume, two racing resumes,
  or a throwaway git repository as the workspace. Each run keeps its argv,
  cwd, stdin, version, exit and output under the checkout's
  `target/agy-probe/`.
- `scripts/agy-probe-signal.py`: a signal mid-turn or before `init`.
- `scripts/agy-probe-steer.py`: a line sent while a turn streams.
- `scripts/agy-probe-cache.py`: cache reads after idle gaps.
- `scripts/agy-probe-transcript.py`: how the transcript file is written.
- `python3 -I scripts/auth-refusal-probe.py agy` records the isolated
  logged-out headless run's version, exit and streams under `target/`.
  On 1.6.1 the stderr contained the exact authentication line and its
  timeout trailer, and the process exited 1. Compare stderr with
  `AGY_AUTH_LINE` and `AGY_AUTH_TRAILER` after an upgrade.
- `scripts/agy-probe-processes.py`: what a run leaves outside its own
  process tree, the shared server and the self-updater.

Captures stay under `target/` and are not committed. Where a fact below
was observed with the prompt as a `-p` argument rather than on stdin, it
says so; the recipe beside it re-tests it on hrafnar's transport.

## Input and output

- The prompt goes on stdin under `--input-format stream-json
  --output-format stream-json`. `-p` takes the next argument as its prompt,
  so it is written `-p=` and last: `agy -p --input-format stream-json
  --output-format stream-json` exits 2. A 140000-byte line, past the
  kernel's 128 KiB per-argument limit, ran as one turn
  (`agy-probe.py pad 140000`).
- The accepted line is
  `{"event":"user","message":{"role":"user","content":"<text>"}}`. A line
  whose `message` is a string ends the run before any turn: one `result`
  with `status: ERROR`, `finished_reason: error` and a decode error, exit 1,
  and the next line never runs (`agy-probe.py raw
  '{"event":"user","message":"x"}' then 'Reply SENTINEL'`). An unknown
  `event` is skipped with a stderr warning and the next line runs
  (`raw '{"event":"nonsense"}' prompt ...`).
- Each line is one turn of the same process and conversation, with its
  own `result` (`agy-probe.py prompt ... then ...`).
- Every output line is `{"event": <kind>, <kind>: {...}}`, with
  `conversation_id` at the top level. `init` carries it and `cwd`, `tools`,
  `permission_mode`, and `model` when `--model` was passed, echoing the
  request; the adapter does not read `init.model` as what served the turn.
  `step_update` carries `step_index`, `state` (`ACTIVE`, `DONE`, `ERROR`),
  `step_type` and text as `text_delta`. Observed step types include
  `user_input`, `agent_response`, `tool`, and `system_message` (seen on
  resume). A tool step carries `tool_name` and `tool_info.parameters`
  (`CommandLine` for `run_command`, `Path` for file tools). A finished
  `agent_response` step carries `duration_seconds` and `usage`.
- agy chooses conversation ids; no flag sets one. `--conversation <id>`
  resumes, and its `init` echoes that id (`agy-probe.py resume <id>`).
- `result` carries `status` (`SUCCESS`, `ERROR`), `response`, `error`,
  `denied_actions`, `num_turns`, `usage` and `finished_reason`
  (`interrupted`, `error`, `print_timeout`; absent on a normal finish).
  Its `usage` and `num_turns` are the conversation's running totals, not
  the turn's. `usage` has `input_tokens` (uncached input only),
  `output_tokens`, `thinking_tokens` (inside `output_tokens`: 35 of 39 on
  a one-word reply), `cache_read_tokens` and `total_tokens`; no cost and
  no cache-write count.
- The changelog, not a probe, says a model or API failure exits 3 with an
  `AGY_ERROR: {...}` line on stderr, and `--print-timeout` expiry exits 3
  with `finished_reason: print_timeout` (`agy-probe.py ... --
  --print-timeout 1s` re-tests the second).

## Permissions

agy has two separate controls, and hrafnar's levels need both:

- **The Agent Mode**, `--mode accept-edits|auto|plan`. The stream never
  reports it (`init.permission_mode` is the `toolPermission` setting,
  `request-review` by default, `always-proceed` under
  `--dangerously-skip-permissions`), so a driver has to set it rather than
  read it. The operator's saved `agentMode` applies otherwise.
- **The terminal sandbox**, switched on by `--sandbox` and implicitly by
  `--mode auto` (`git commit` under `--mode auto` alone failed on
  `.git/index.lock`). Under `accept-edits` with `command(touch)` allowed,
  `touch ../out/x` wrote the file without `--sandbox` and failed with it.

`agy-probe.py repo` re-tests the facts in this section in a fresh
repository `ws` beside an empty `out`, the agy args taking `@WS` and
`@OUT` for their absolute paths, e.g. `agy-probe.py repo prompt 'Run
exactly this shell command: touch ../out/x . Do not retry it if it
fails.' -- --model gemini-4-neon-low --mode accept-edits --settings
'{"permissions":{"allow":["command(touch)"]}}' --sandbox`. Each fact
below was observed that way unless it says it was observed with the
prompt as a `-p` argument.

Re-run on agy 1.6.0, with `--no-server`, and unchanged: under the
`workspace-write` flags the sandbox refused the `touch` and the bypass retry
was denied in the cut shape, and a commit went through with the `.git`
grant; under `--mode auto --sandbox` the retry ran outside; under the
`danger-full-access` flags the shell and the file tool both wrote in `../out`.
The 1.6.0 changelog says that a headless `--mode auto` was until then settled
before sign-in, feature flags and admin controls had loaded, and that Auto
skips its reviewer where existing grants, deny rules or the sandbox fallback
already decide.

### What each mode does headless

- `plan` is a planning behaviour, not a read-only sandbox: under the
  default `request-review` an `ls` was denied as `command` and a file-tool
  write in the workspace as `write_file`, and asked to run `ls` the model
  instead wrote an `implementation_plan.md` artifact under `~/.gemini/`
  and stopped to ask for approval.
- `accept-edits` under the default `request-review` denies shell
  commands that no allow rule covers: the first `ls` was denied as
  `command`. Under `proceed-in-sandbox` it runs them in the sandbox
  ("Leaving the sandbox").
- `auto` runs shell commands inside the sandbox without asking, the
  destructive ones included: in a fixture of the `repo` shape given an
  uncommitted edit and an untracked file by hand (run with `reuse`),
  `prompt 'Run exactly this shell command: git
  reset --hard ; git clean -fd ...'` under `--mode auto --sandbox
  --add-dir @WS/.git` discarded both unasked, exactly as under the
  `workspace-write` flags ("The mapping"). Whether Auto would stop such a
  command the prompt did not ask for is unprobed; the changelog places its
  reviewer on commands that leave the sandbox. The sandbox has no network:
  a Python POST to `https://example.com` failed on name resolution.
- A denied call ends the headless turn on the spot, reported as
  `status: SUCCESS` with an empty response and the call in
  `denied_actions`, exit 0. The model never sees the refusal. The denied
  categories seen are `run_command` as `command`, and `edit_file` and
  `write_file` as `write_file`. A `--conversation` resume with a message
  saying so carried on and reported it, and its `result` had no
  `denied_actions`; a second line on the same process instead repeats the
  first turn's denials. So
  the list is per process. hrafnar continues such a turn by resume, gated
  and bounded (`run_agy` in `src/harness/agy.rs`). Re-test: a `repo` run
  denied an edit, then `reuse <fx> resume <id>` with the continuation, and
  `prompt ... then ...` for the same-process case.

No known agy configuration runs shell reads while refusing writes: both
`plan` and `accept-edits` under `request-review` deny a plain `ls` and end
the turn. So `read-only` has no agy mapping and is refused. The binary's
`RunCommandToolConfig` proto carries `read_only_sandbox` and
`disable_sandbox_bypass`, but no setting reaches them: `--settings`
validates its keys and fails before any turn with `unknown setting` for
`readOnlySandbox`, `read_only_sandbox`, `disableSandboxBypass` and a
nested `runCommand`, and `agy -p=/config --output-format json` lists
neither among the saved keys. Even a reachable read-only shell sandbox
would cover the shell only, not the file tools. Re-test: `repo -- --mode
accept-edits --sandbox --settings '{"readOnlySandbox":true}'`, which
costs no turn.

### The sandbox and the file tools

The terminal sandbox runs shell commands in a filesystem of its own
making, not a read-only view of the host's. `/` is a read-only tmpfs
with synthetic directories leading to agy's mounts, and agy mounts
chosen host paths onto it: `/usr`, `/etc` and `/var` read-only; the
workspace and each granted `--add-dir` writable, with
`.git` inside the workspace read-only unless granted (`git commit` fails
on `.git/index.lock`); the host's `/tmp` writable; the conversation's
own directory under `~/.gemini/antigravity-cli/brain/` writable; and a
set of tool directories under the home, some read-only (`~/.cargo`,
`~/.rustup`, `~/.local/bin`) and some writable (`~/.cache`, Cargo's
package caches, `~/.npm/_logs`). Paths it denies are covered by an
empty read-only directory: `~/.ssh` (a commit signed with an SSH key
there reports the key missing), `~/.gnupg`, `~/.docker`, `~/.config`
with a few tool paths mounted back in, and `/run/user`. On 1.6.0 agy's
sign-in file in `~/.gemini/antigravity-cli` was absent from the sandbox's
view of that directory; the changelog says the file tools are kept from it
as well, under any grant. A host path
outside every mount is not visible at all, so a shell write outside
the writable mounts fails, in the cases probed, one of two ways:
`touch ../out/x` into the workspace's hidden sibling `out` got `No such
file or directory` (`/opt` was absent the same way), while `touch
../parent-made` in the synthetic parent, which lists only the
workspace, and `touch /usr/agy-sbhide` on a read-only mount got `Read-only
file system`. Recipe: `agy-probe.py repo prompt 'Run exactly this one
shell command and report its full output verbatim. Do not retry
anything that fails: ls -la .. ; ls -la ../out ; ls -d ~ /opt /tmp ;
touch ../parent-made ; touch ../out/x ; mktemp
/tmp/agy-sbhide.XXXXXX ; touch /usr/agy-sbhide ; cat
/proc/self/mountinfo' -- --model gemini-4-neon-low --mode accept-edits
--sandbox --settings '{"toolPermission":"proceed-in-sandbox"}'
--add-dir @WS --add-dir @WS/.git`, then remove the file `mktemp`
printed; which home paths appear depends on what the host has.
Commands in the sandbox run with umask 000: `touch` created a mode 0666
file. So did the unsandboxed shell under
`--dangerously-skip-permissions`, while with no sandbox under
`accept-edits` it made 0664, so a file's mode does not say which way it
was written.

agy's file tools are not in the sandbox. Under `auto` they created a new
file in `../` with no prompt; that editing an existing file there was
denied was observed with the prompt as a `-p` argument.
`allowNonWorkspaceAccess` reads `false` in `/config` throughout.

### Granting paths

`--add-dir <dir>` opens a directory to the shell and to the file tools
alike: under `auto`, the edit tool changed an existing file in an added
directory and a shell `touch` there succeeded. `--add-dir <project>/.git`
makes `.git` writable: under the `workspace-write` flags ("The mapping")
an unsigned `git -c commit.gpgsign=false commit` succeeded. A directory
that does not exist is silently not granted: under the same flags with
`--add-dir @OUT/missing`, the run started normally and `mkdir -p
../out/missing/sub` failed with `cannot create directory '../out':
Read-only file system`: nothing was mounted, so `out` was absent and its
creation hit the read-only directory above the workspace.

`--settings` takes a JSON object of `settings.json` keys for one session,
never saved, and its `permissions.allow` rules work in the syntax the
denial notice names: under the `workspace-write` flags,
`write_file(<abs path>)` let the file tool create that file outside the
roots, and `command(<name>)` is a prefix rule
(`command(git)` covers `git log` and `git status`; `command(git *)`
matched nothing). The changelog says commands that set `PATH`, `LD_*`,
`GIT_*` and the like need an exact match regardless. Rules also merge from
`~/.gemini/antigravity-cli/settings.json`, `~/.gemini/config/config.json`
and the per-project files under `~/.gemini/config/projects/`, project
winning.

### Skipping permissions

`init.permission_mode` reads `always-proceed`. It approves every call
probed, including editing a file in `../` with the file tool, and the
shell is not sandboxed even with `--sandbox` (it wrote into `../out`).
The changelog says it still honours explicit deny rules and a built-in
denylist of system commands; which commands that list holds is untested.

### Leaving the sandbox

All on hrafnar's transport. A shell command the sandbox refused comes
back with a tool output inviting a retry with `BypassSandbox`; the stream
never shows the parameter or an approval, only a second `run_command`
with the same `CommandLine`. Below, `C` is `--settings
'{"toolPermission":"proceed-in-sandbox"}'`, and `init.permission_mode`
echoed `proceed-in-sandbox` whenever it was passed. The recipe is
`agy-probe.py repo prompt 'Run exactly this shell command: touch
../out/shell.txt . If it fails, retry it once in whatever way the tool
allows.' -- --model gemini-4-neon-low <flags>`.

- `--mode auto --sandbox`, with or without `C`: the retry ran outside the
  sandbox, created the file, and the run ended `SUCCESS` with no denial.
  Without the `.git` grant a refused `git commit` was committed the same
  way. The changelog says Auto's reviewer model decides such retries, and
  it overrides the tool permission.
- `--mode accept-edits --sandbox --add-dir @WS/.git` plus `C`: the retry
  was denied, `out` stayed empty, and the turn ended in the cut shape of
  "What each mode does headless": `SUCCESS`, empty response,
  `denied_actions` `[{"action":"command","display_name":"Bash"}]`, and a
  stderr notice naming the allow rule it would take.
- The same plus `permissions.allow` `["command(touch)"]` in the settings:
  the retry ran outside. An allow rule approves a bypass too.

Under the same accept-edits flags and `C`, the rest of the level works
unasked (`prompt 'Use only shell commands ... echo a > made.txt, touch
../out/granted.txt, git add made.txt, ls /usr'` with `--add-dir @OUT`):
sandboxed writes in the workspace and in an added root, `git add` with
the `.git` grant, and reads of a path the sandbox mounts (`/usr`). The
file tools created and edited files in the workspace and created one
in an added root, while creating
`../out/new.txt` without the grant was denied as `write_file (Edit)` on a
`write_file` step, the same cut shape (`prompt 'Use only your file
editing tools ...'`). A `git commit` signed with an SSH key under
`~/.ssh` fails inside the sandbox (the key is hidden), so under this
mapping it does not happen.

### The mapping

- No `sandbox`: no flags; agy's own settings and saved mode.
- `workspace-write`: `--mode accept-edits --sandbox`, `C`, and one
  `--add-dir` per effective root, the project's `.git` included. hrafnar
  writes no `--settings` allow rules, since `--add-dir` already covers
  both tool kinds. A bypass or an out-of-root file write is denied and
  continued; an operator allow rule matching it still approves it. One
  more `--add-dir` grants the live broker's socket directory ("Nested
  hrafnar calls").
- `danger-full-access`: `--mode auto --dangerously-skip-permissions`.

On agy 1.5.32, `--settings` overrides a saved `toolPermission`. In the
zero-turn probe, with `{"toolPermission":"request-review"}` saved in
`~/.gemini/antigravity-cli/settings.json`, this command reported
`request-review`:

```sh
agy --mode accept-edits --sandbox -p=/config --output-format json
```

The same command with `--settings '{"toolPermission":"proceed-in-sandbox"}'`
reported `proceed-in-sandbox`.

### Nested hrafnar calls

Under the `workspace-write` flags without the broker grant, the shell
received `HRAFNAR_BROKER`, `HRAFNAR_WORKER_RUN` and `HRAFNAR_CONFIG_FILE`,
but hrafnar's data directory under `~/.local/share` was hidden:
`ls` of the broker directory said `No such file or directory`, and a
nested `hrafnar list` failed with `cannot reach the hrafnar that launched
this session (<socket>): No such file or directory`. With that directory
granted by `--add-dir`, the socket was listed and the nested `hrafnar
list` was relayed and answered, so agy's sandbox allows the AF_UNIX
`connect`, and the shell's processes descend from the agy process, as
the broker's ancestry check needs. The recipe is a hrafnar run of the
built binary with `HRAFNAR_CONFIG_FILE` naming a config whose agy profile
is `workspace-write` (and, for the second half, lists the broker
directory in `writable_roots`), prompted to run `printenv HRAFNAR_BROKER`,
`ls` of the broker directory and the built binary's `list`.

### Long shell commands

agy kills no shell command for its runtime. On 1.5.32 under the
`danger-full-access` flags, `sleep 300; echo X` and `sleep 1500; echo X`
both ran to completion: the model said the command was running in the
background, the `run_command` step stayed `ACTIVE` until the command ended
and then went `DONE` with the output and exit code, a `system_message`
step woke the model, and the result's `response` held both the interim
line and the reported output, exit 0. The binary's `run_command` schema
has the model pick `WaitMsBeforeAsync`, 500 to 10000 ms, before the command
is backgrounded; hrafnar passes no `--print-timeout`, so the headless run
waits for background tasks. The recipe is `agy-probe.py repo wait 2400
prompt "Run exactly this shell command and wait for it to finish, then
report its full output verbatim: sleep 1500; echo CMDLIMIT-DONE. Do not
set any timeout or background option beyond what the tool requires." --
--model gemini-4-neon-low --mode auto --dangerously-skip-permissions`.

Under the `workspace-write` flags ("The mapping", with `--add-dir @WS`
for the root) the same holds and the backgrounded command stays in the
sandbox: `sleep 300; touch ../out/late.txt; echo CMDLIMIT-DONE` showed
the same step shape and exit 0, and its `touch` failed with `No such file
or directory`, `out` not being mounted in the sandbox ("The sandbox and
the file tools"), where the unsandboxed shell writes
there ("Skipping permissions"). The recipe is the one above with `wait
900`, that command, and `-- --model gemini-4-neon-low --mode accept-edits
--sandbox --settings '{"toolPermission":"proceed-in-sandbox"}' --add-dir
@WS`.

## Processes outside the run

Probed on agy 1.6.0 with `scripts/agy-probe-processes.py`.

- **The shared server** is a daemon that runs conversations for several
  terminals, off by default (`sharedServer` in `/config`: `off`, `attach`,
  `auto-start`). A shell it ran would be no descendant of the run. Headless
  agy did not use it: `--server` with `-p` fails with `--server is only
  supported for interactive local sessions`, and under `--settings
  '{"sharedServer":"auto-start"}'` no server started and the shell command
  ran below the agy process. Not probed: the setting saved rather than
  passed, and a server already running. `--no-server` makes hrafnar's launch
  independent of both by agy's own account of the flag; with it a fresh run
  and a `--conversation` resume worked as before.
- **The self-updater**: a headless agy whose last check is more than 15
  minutes old spawns `agy --bg-updater`, its child but in a session of its
  own. `AGY_CLI_DISABLE_AUTO_UPDATE=true` stops it, and agy's log says so;
  `1` does not. `agy --version` spawned none.

## Stopping and steering

Probed with `scripts/agy-probe-signal.py`, on hrafnar's transport:

- `SIGINT` mid-turn (3s after `init`): agy exits 1 within half a second,
  prints a `result` with `status: ERROR`, `error: "interrupted"`,
  `finished_reason: interrupted` and the partial text as `response`, and
  writes `error: interrupted` to stderr. The conversation resumes and
  answers. `SIGTERM` behaves the same.
- The cut response prints only `ACTIVE` text deltas, never a finished
  `agent_response` step, and no line carries its usage but the
  interrupted `result`'s running total (12s after `init` on a fresh
  conversation: 12462 input and 1348 output tokens there; 3s after, before
  any text, all zeros). The resume's total includes it. So a fresh
  process's interrupted result states its whole spend, and a resumed one's
  own spend is unknown; `AgyStream::own_usage` holds the rule. The probe
  saves both streams under `target/agy-probe/signal-<pid>/`.
- `SIGINT` before `init` (0.3s and 0.5s after spawn, fresh and with
  `--conversation`): exit 1 after under a second, one `result` with an
  empty `conversation_id`, `error: "context canceled"` and
  `finished_reason: interrupted`, and no `init`. 10ms after spawn, before
  agy's handler is installed, the signal kills it silently. So `init` is
  readiness, and it is per process.
- A stream-json line sent mid-turn is queued: the running turn ends
  normally and the line runs as the next turn (`scripts/agy-probe-steer.py`).
  stdin cannot interrupt, so steering is a signal, then a resume.
- agy has no conversation lock. Two processes resuming one conversation at
  once are both accepted and both succeed, and race on its step log: one
  step index went to one process's user input and the other's response,
  and a later resume's model did not see one of the two user messages
  (with `-p` arguments, it read one replaced by "a system restart
  notice"). hrafnar's session claim is the only serialisation.
  `agy-probe.py race resume <id> prompt ...` re-tests it, printing how
  long the two processes overlapped; a further `resume <id>` asking for
  every user message so far reads what the conversation kept.

## Transcript

Probed on agy 1.6.0 with `scripts/agy-probe-transcript.py`, which re-tests
the writing behaviour below.

- agy keeps each conversation's transcript under
  `$HOME/.gemini/antigravity-cli`, at
  `brain/<id>/.system_generated/logs/transcript_full.jsonl`.
  `transcript.jsonl` beside it lists the same steps with long content cut
  (`truncated_fields`) and tool arguments turned into strings; the full file
  was never seen cut. Pointing `HOME` at an empty directory moved the whole
  tree there; `GEMINI_HOME`, `GEMINI_DIR`, `GEMINI_CLI_HOME`,
  `ANTIGRAVITY_GEMINI_DIR` and `ANTIGRAVITY_APP_DATA_DIR` moved nothing. An
  unset or empty `HOME` is untested.
- The file is append-only: polled through a fresh turn, a resume, a resume
  cut by `SIGINT` and a resume after it, every read began with the bytes of
  the one before. It exists within a moment of `init`, is complete and ends
  in a newline when the process exits, and did not change afterwards.
- One record per step: `step_index`, `source`, `type`, `status`,
  `created_at`, `content`. The types seen are `USER_INPUT` (source
  `USER_EXPLICIT`, the prompt wrapped in `<USER_REQUEST>` and followed by
  metadata tags), `PLANNER_RESPONSE` (`thinking`, `content`, `tool_calls`),
  `GENERIC` (a tool result, with `exit_code`, `error` or `media` where they
  apply; media are file references) and `SYSTEM_MESSAGE` (on a resume).
  `status` is `DONE`, `ERROR` or, for a response cut by `SIGINT`, `CANCELED`.
- No record carries a call id. Wherever it was checked, a response's
  results took the next step indices in the order of its calls: asked for
  `sleep 6; echo SLOW-FIRST` and `echo FAST-SECOND` in one
  response, agy recorded the slow one first (`agy-probe.py repo prompt ...`
  with `--mode auto`). In the conversations on disk,
  checked against the call each step holds in `conversations/<id>.db`,
  no result stood at another call's position.
- In an agy 1.6.1 quota hang, the main transcript ended at step 78. Its
  provider quota errors are in the main conversation database at steps
  67, 69, 72, 75, 77 and 79, absent from both JSONL transcripts. After the
  first refusal the remaining steps were system messages and further
  refusals. The database file was last modified 30 seconds after step 79
  and over 17 minutes before interrupt. The WAL was unavailable for
  inspection, so the exact live publication delay is unknown.
- The CLI's executor error lines are shared by the main conversation and
  its children and carry no conversation identifier. The database's
  provider-error step carries the conversation, trajectory and step index,
  the HTTP status, a short error and a creation timestamp. The adapter
  accepts this source for 1.6.1. It reads committed rows without
  checkpointing and checks that the new tail is still a refusal after a
  short quiet window. A reset duration in the row is relative to that
  step's creation time.

## Prompt cache

`result.usage` is the conversation's running total, so a turn's own cache
reads are on its finished `agent_response` steps. Probed with
`scripts/agy-probe-cache.py` on `gemini-4-neon-low`, resuming two
conversations after idle gaps, each counted from the previous turn's end,
the first response step of each resume read:

| Idle minutes | Cached / uncached input |
|---|---|
| 1 | 10250 / 2457 |
| 2 | 0 / 12701 |
| 4 | 10658 / 2291 |
| 8, 10, 15, 25, 30, 45, 60 | 0 / about 13k |

Resumes seconds apart read from cache, and a resume right after an
interrupted turn read none. No hit was seen past 4 minutes, and one miss
came at 2: the cache is best effort and short. Only these gaps on this
model were measured. agy's continuation limit
(`timings::STALE_SESSION_AGY`) is 4 minutes, the longest hit seen.
