# agy (Google Antigravity CLI) as a harness

Research for a possible fifth harness. agy is closed source (a prebuilt Go
binary, no licence), so there is no `research/` checkout: every fact is from
`agy --help`, `agy changelog` (release notes, the richest source) or a probe.
Read against agy 1.5.32.

## Settled by the changelog

Headless surface:

- `-p <prompt>` runs one turn. `--output-format stream-json` emits NDJSON:
  typed `init`, `step_update` (closed `step_type` vocabulary) and a terminal
  `result`. `json` gives one object.
- `--input-format stream-json` (requires stream-json output) reads one JSON
  message per line from stdin and runs a turn for each, in one conversation.
  A driver can keep a session open: a candidate for `hrafnar message`.
- `--conversation <id>` / `-r` / `--resume` resumes; `-c` the most recent. An
  unknown id exits non-zero with `conversation "<id>" not found` before
  creating a session. agy chooses ids; there is no `--session-id` to set one.
- `--settings` takes a JSON object of `settings.json` keys, inline or a path,
  for that session only, never saved. Adding a permission rule under it works.
- `--model` hard-fails in `-p` when it can't resolve, listing models. `--effort`
  takes none to max. `--agent` with an unknown name exits 1.
- `--json-schema` must have an object root, else exit 1 at startup.
- `--print-timeout`: default unlimited. On expiry the run exits 3, prints an
  `AGY_ERROR` line naming tasks it terminated, writes `[agy] print timeout
  after ...` to stderr, and the result has `finished_reason: print_timeout`.

Result and errors:

- `result` carries `status` (`SUCCESS`/`ERROR`), `error`, `denied_actions`,
  usage with `cache_read_tokens`, and `finished_reason` (`print_timeout`,
  `interrupted`, `error`; omitted on a normal finish).
- A turn ending on a model or agent API failure exits 3 with a structured
  `AGY_ERROR: {...}` JSON line on stderr (status, HTTP or gRPC code,
  retryability, error id). Fatal errors carry an `error:` marker on stderr.
- Usage errors exit 2. Tool errors and permission denials are not fatal.
- Ctrl+C gives `finished_reason: interrupted` and a non-zero exit (probed
  below).

Permissions:

- Headless default mode is Auto where the terminal sandbox works (Linux
  needs unprivileged user namespaces; AppArmor may block them), else Default.
  `--mode accept-edits|auto|plan`.
- In `-p` a call that would prompt is soft-denied, named on stderr with the
  allow rule needed, and listed in `denied_actions`.
- Auto mode sends commands that would leave the sandbox to a reviewer agent
  (a Gemini Flash model): extra latency and quota per such command.
- `--dangerously-skip-permissions` approves all tools except a system command
  denylist and explicit deny rules.
- The terminal sandbox makes `.git` read-only and blocks `~/.config`,
  `~/.docker`, `~/.kube`, `~/.git-credentials`. A read-only `.git` breaks a
  run that commits; that needs a grant or a mode outside the sandbox.
- Rules merge from the CLI `~/.gemini/antigravity-cli/settings.json`, the
  shared `~/.gemini/config/config.json`, and per-project files under
  `~/.gemini/config/projects/`; project wins. Rule syntax includes
  `command(...)` and `mcp(server/tool)`; `unsandboxed(...)` is deprecated.

Context:

- Reads workspace `AGENTS.md`, `GEMINI.md` and `.agents/rules/*.md`, and
  global rules under `~/.gemini/` and `~/.gemini/config/`. Rule files are cut
  at 24 KB. Custom agents live in `.agents/agents/`.
- Prompt caching exists (`cache_read_tokens`); its lifetime is unknown.

## Probed

A plain `agy -p "say hi" --output-format stream-json` on a fresh login:

- Every line is `{"event": <kind>, <kind>: {...}}`.
- `init`: `conversation_id` (a UUID), then `init.cwd`, `init.tools` (60
  names, browser tools included) and `init.permission_mode`. No model.
- `step_update`: `conversation_id`, `step_index`, `state` (`ACTIVE`,
  `DONE`), `step_type` (`user_input`, `agent_response` seen). Text streams as
  `text_delta`; the `DONE` step adds `duration_seconds` and `usage`.
- `result`: `conversation_id`, `status`, `response` (the full text),
  `duration_seconds`, `num_turns`, `usage`. Empty `denied_actions` and an
  absent `finished_reason` are omitted.
- `usage`: `input_tokens`, `output_tokens`, `thinking_tokens`,
  `cache_read_tokens`, `total_tokens`. No cost, no cache-write count.
- `permission_mode` was `request-review`, not the Auto the changelog says
  headless runs default to. Maybe the plan doesn't offer Auto.
- The base prompt was 12.4k input tokens, with no cache reads on a first turn.
- Exit 0, stderr empty.

Resume (`--conversation <id>` with a new `-p` prompt, a minute later):
`init` reports the same id, `step_index` continues from the stored history,
the reply knew the first turn, and the turn read 10.2k of 12.7k input tokens
from cache. `input_tokens` counts uncached input only. The `result` `usage`,
`num_turns` and `duration_seconds` are the conversation's totals, not the
turn's; the `DONE` `agent_response` step carries the turn's own usage.

Resume with the prompt on stdin (`--conversation <id> --input-format
stream-json --output-format stream-json --model gemini-4-neon-low -p=`, one
162 KB line from `notes/agy_bigline.py`, then EOF): `init` echoed the
requested id, the reply used the conversation's history, one `result`, exit
0. This is the transport the adapter uses. The same step reported 108 output
and 100 thinking tokens for 8 visible characters, so `thinking_tokens` is
inside `output_tokens`.

Steering input (`--input-format stream-json --output-format stream-json`):

- `-p` takes the next argument as its prompt, so the flag must be written
  `-p=` (empty) or come last; `-p --input-format ...` exits 2.
- The accepted line is
  `{"event":"user","message":{"role":"user","content":"<text>"}}`. Found from
  the binary's strings (`notes/agy_strings.py`): a `user` event missing
  `message` is an error, and `message` decodes into a Go struct
  `printmode.StreamInputUserMessage`, so a plain string is refused.
- An unknown `event` is skipped with a stderr warning. A line that fails to
  decode ends the run: an `ERROR` result, `finished_reason: error`, exit 1.
- Each line is a turn in one conversation, each with its own `result`; the
  second turn remembered the first and read from cache. Lines sent while a
  turn runs are untested.

Signals mid-turn (`scripts/agy-probe-signal.py`, 3s after `init`): SIGINT
and SIGTERM behave the same. agy exits 1 within half a second, prints a
`result` with `status: ERROR`, `error: "interrupted"`,
`finished_reason: interrupted` and the partial text so far as `response`,
and writes `error: interrupted` to stderr. Both conversations resumed and
answered. Neither resume read from cache (one probe each).

Modes: `init.permission_mode` is the `toolPermission` setting
(`request-review` here), not the Agent Mode; `agy -p=/config` shows both
without a turn. On this plan the saved `agentMode` is `auto` and
`enableTerminalSandbox` is `false`. The stream never reports the Agent
Mode, so a driver must set `--mode` rather than read it.

Permissions under Auto (one checklist prompt, the model reporting each
action; the files were checked and removed afterwards):

| Action | Result |
|---|---|
| `ls`, `git status --short` | allowed |
| write a new file in `target/` | allowed |
| write through a symlink out of the workspace | allowed |
| write a new file in `../` with the file tool | allowed, no prompt |
| edit a tracked file | allowed |
| `touch ../x` in the shell | refused: `Read-only file system` |
| read `/etc/hostname` | allowed |

The shell runs sandboxed even with `enableTerminalSandbox` off, and its
refusal invites the model to retry with `BypassSandbox`, which `-p` would
deny. The file tools are not sandboxed: Auto lets them create new files
outside the workspace, as the changelog says.

`/model` without a turn: the default is `gemini-4-neon-high`. Model ids
fuse the model and the effort (`gemini-4-neon-low` to `-xhigh`); the plan
also lists Carbon, Hydrogen, Orchestrator variants and Claude Opus and
Sonnet 5.5, none at `max`.

Models: hrafnar will only offer `gemini-4-neon-low`, `-medium` and
`-high`; probes from here on pass `--model gemini-4-neon-low`.

A denial ends the run (neon-low, three modes, one checklist each):

- Auto, with or without `--sandbox`: `ls` and a new file in `target/` ran;
  replacing a word in an existing file in `../` (not in a repository) was
  denied. accept-edits: the first `ls` was denied as `command`.
- Every denial ended the turn on the spot: `response` empty, `status`
  `SUCCESS`, exit 0, the action in `denied_actions`
  (`{"action":"write_file","display_name":"Edit"}`), and on stderr
  `jetski: no output produced - a tool required the "<action>" permission
  that headless mode cannot prompt for, so it was auto-denied`, naming
  `permissions.allow` and `--dangerously-skip-permissions`. The model never
  saw the refusal or carried on. A driver must treat a non-empty
  `denied_actions` as a failed run.
- `--sandbox` changed nothing visible under Auto, which sandboxes the shell
  anyway.
- agy cuts the turn, not the model. Told to end with a report and
  `FINISHED` "whatever happened", the model ran `git log`, attempted the
  denied edit, and the `result` followed the denied tool step directly:
  no further `agent_response` step, no inference after the denial.

The workaround is a continuation turn. The conversation survives the cut:

- Resumed (`--conversation <id>`) with "your last tool call was refused
  and your turn was cut off; do not retry it; continue", the model carried
  on with the remaining steps, reported the refusal correctly, and ended
  with `FINISHED`. The turn read 10.7k tokens from cache.
- Under `--input-format stream-json` the denial ends only the turn, not
  the process: a continuation line queued behind the task ran as the next
  turn on the same process, with the same good outcome
  (`notes/agy-deny.jsonl`).
- `denied_actions` on a `result` is the process's, not the conversation's:
  the same-process continuation's `result` still listed the first turn's
  denial, but the resumed process's `result` (capture 854450, resuming the
  denied 853940) had cumulative `usage` and no `denied_actions` at all.
  hrafnar continues by resume, so each process's list is its own.

Per-run grants through `--settings` work, in the rule syntax the denial
notice names:

- `{"permissions":{"allow":["write_file(<abs path>)"]}}` under Auto let the
  edit tool replace a word in the existing file in `../` that was denied
  without it; the run finished and replied normally.
- `{"permissions":{"allow":["command(ls)"]}}` under accept-edits let `ls`
  run; `git log -1 --oneline` was then denied and ended the run.
- `command(git)` is a prefix rule: `git log -1 --oneline` and
  `git status --short` both ran, `ls` was denied. `command(git *)` matched
  nothing: the first `git log` was denied. Grant a command family by its
  bare name. The changelog says some commands (ones setting `PATH`,
  `LD_*`, `GIT_*` and the like) need an exact match regardless.

Two `agy` resuming one conversation at once (both started together):
neither is refused and there is no lock. They raced on the step log: one
wrote steps 4 to 6, the other 6 to 8, and a later resume found the second
run's user message replaced by "a system restart notice" while its reply
survived. The driver must serialize runs on a conversation itself.

`init` carries `model` when `--model` is passed (absent on the default).
Both racing resumes, about 12 minutes after the conversation's last turn,
read 10.2k tokens from cache, so the cache outlives a 12-minute idle gap.

`--add-dir <dir>` opens that directory to the sandboxed shell: under Auto,
`touch ../x` succeeded with `--add-dir` naming the parent, where it was
`Read-only file system` without. The file came out `-rw-rw-rw-`: sandboxed
commands run with umask 000.

`--dangerously-skip-permissions` sets `init.permission_mode` to
`always-proceed` and allowed everything probed: overwriting an existing
file in `../`, `touch ../x` from the shell without `--add-dir`, a shell
write in `target/`, `git log`. The shell is not sandboxed in this mode, so
it trades the denial-ends-run failure for no containment at all. Adding
`--sandbox` changed nothing: `touch ../x` still succeeded. No probed flag
combination gives both no denials and a contained shell; the nearest is
Auto plus `--add-dir` for each writable root plus `--settings` allow rules
for what Auto would deny. The system command denylist it still enforces is
untested.

Quota (`agy usage --output-format json`, no turn spent): two groups, Gemini
models and "Claude and GPT models", each with a weekly and a 5-hour bucket
giving `remaining_fraction` and `reset_time`. Use is charged in proportion
to token cost, so a cheaper model or effort stretches it. This session's
probing used about 3% of the weekly Gemini bucket.

A message sent mid-turn (`scripts/agy-probe-steer.py`) is queued: the first
turn ran to its end and printed its `result`, then the message ran as the
next turn. stdin cannot interrupt a turn; steering a running agy means a
signal, then a resume.

Permission mapping probes (`notes/agy_perm_probe.sh`, results now in
`reference/agy.md`): `--sandbox` is the shell-sandbox switch under
accept-edits; plan mode is not read-only; `--add-dir <project>/.git` lets
the shell commit; `--add-dir` opens a directory to the file tools too; a
missing `--add-dir` directory is silently not granted.

## Open

1. Whether a turn cut short by a signal always loses the cache, or only
   when it is cut before the prompt is cached.
2. How long past 12 minutes an idle conversation keeps its cache.
3. Which commands `--dangerously-skip-permissions` still blocks.
4. Whether a nested `hrafnar` run from agy's sandboxed shell reaches the
   broker: the shell must receive `HRAFNAR_BROKER` and be able to connect
   to the socket under hrafnar's data root. Unprobed.
5. Whether a `--settings` deny rule can confine agy's file tools to the
   project and roots in a `workspace-write` run without also denying the
   project. Unprobed; today they can create new files anywhere.
6. The 12-minute cache claim in "Probed" rests on cumulative figures. In the
   captures of the two racing resumes, each run's own DONE `agent_response`
   step has `cache_read_tokens: 0`; the 10.2k appears only in `result.usage`,
   which is the conversation's total. So the cache outliving a 12-minute idle
   gap is unestablished, and item 2 above builds on it. Re-probe from the
   steps' own usage, then correct the note.
7. `src/cli.rs` help text still names harnesses by hand in several places
   (the sandbox and denial paragraphs), against the `render` rationale that
   hand lists drift. Agy was added to them by hand; no test covers them.
8. `scripts/agy-probe.sh` saves stdout, stderr and exit status but not the
   argv, so a capture under `target/agy-probe/` cannot be matched to the
   flags it ran with except from the note's prose. Record the argv beside
   the capture.
