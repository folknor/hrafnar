# maki

What maki was observed to do, which the maki arms of
`src/harness/claude_compat.rs` and `claude_stream.rs` rest on. maki is a
coding agent that runs open models (DeepSeek, Qwen, Kimi, GLM and others,
directly or through OpenRouter) and is driven by claude's runner because
its headless mode reproduces Claude Code's stream-json format. Source
findings are from the `research/maki` checkout at `v0.7.3`; probes ran
against maki 0.7.3 (`scripts/maki-probe.sh`,
`scripts/maki-probe-signal.py`), and for refused calls against 0.7.4
(`scripts/maki-probe-denial.py`). Re-run all three after a maki upgrade,
because upstream changes fast.

## Flags maki ignores

maki accepts 15 Claude Code flags only to ignore them with a warning
(`Cli::warn_ignored_flags`). `MAKI_IGNORED_FLAGS` is a copy of that list.
`--effort` is among them: the thinking level comes from config
(`always_thinking`), else from the level last used anywhere on the host
(`setup::remember_thinking`), and a resumed headless session does not take
the level stored with it.

A flag only some run paths read is refused with exit 1 on the others
(`Cli::check_run_path_flags`): `--permission-mode`, which only SDK mode
reads, fails a plain `-p` launch (probed).

The model id is maki's own `provider/model-id`: `openrouter/free` names a
model `free` that OpenRouter doesn't have (probed: a 404 result).

## Permissions

Under `-p` any call that would prompt is denied. maki reads its global
`permissions.toml` and the project's `.maki/permissions.toml`; an untrusted
project's config sets no defaults while its deny rules still apply.
Headless maki still applies a saved trust answer and the operator's
`trust.paths` patterns (`cmd/tui.rs`, `policy_grant`). The built-in rules
allow `write`, `edit`, `multiedit` and `edit_lines` inside the working
directory and `task` everywhere.

A refused call goes back to the model as a tool result, and nothing else a
run leaves says so reliably. The `-p` `result` has no denial list (only SDK
mode's does, and it is always empty), and the session file of a `-p` run
holds messages alone, without the per-child state the interface saves for
`batch`. `maki.log` has a line per refusal, but every maki on the host writes
that file, a deny rule's line names no session, and `MAKI_LOG` can turn it
off. Telemetry counts refusals exactly, but drops events under load and at
exit, and pointing it at `hrafnar` would take it from the operator's
collector. So `maki_denials` reads the results.

Under stream-json the calls of one response are an `assistant` event's
`tool_use` blocks, and all their results one `user` event, `message.content`
holding maki's own `ContentBlock`s (`print.rs`, `ToolResultsSubmitted`). A
subagent's carry `parent_tool_use_id`. Captured on 0.7.4 with
`scripts/maki-probe-denial.py`, from a scripted model and once from a real
one; the source of 0.8.0 has the same shapes:

- **Direct**: `is_error: true`, and `content` is the gate's message, whole:
  `Permission denied for`, the tool in backticks, the scope in parentheses, a
  colon, the reason, and a fixed closing sentence or a plugin's words.
- **In `batch`**: a section per child in call order, `## <tool>`, then the
  output, with `[ERROR] ` before a failed child's, then a summary with the
  number that failed. The result is an error only when the batch was
  cancelled. Output is raw, so a child can print lines that read like
  sections. Instruction files the calls turned up follow the summary.
- **In `code_execution`**: the call raises `RuntimeError` in the script. If
  nothing catches it, the result is an error holding the traceback, which
  underlines the failing expression when that was a call and not when it was
  a `raise`. A long error is cut in the middle, and one whose text holds
  `time limit exceeded` is replaced by a timeout notice (source only). If the
  script catches it, the result holds what the script
  printed, which can be nothing, and maki's own `gather` catches.

An allowed `bash` that prints a saved refusal and fails is told apart by the
`Exit code` line maki adds. The probe's streams are the test fixtures; after
a maki upgrade, run it again and compare.

## Reading the run

The first line is
`{"type":"system","subtype":"init",session_id,cwd,tools,model}`, the last a
`result` with `is_error`, `subtype` (`success` or `error`), `num_turns`,
`result`, `stop_reason`, `session_id`, `total_cost_usd` and `usage`
(Claude's four token fields). maki sets `is_error` only for `cancelled`, so
`max_tokens`, `max_turns`, `dropped` and `compact` arrive with
`is_error: false`.

Exit codes, probed:

- **0**: also a provider failure, with `is_error: true` and
  `stop_reason: null` (an API 402, and OpenRouter's 404 for an unknown
  model, the API error as `result`)
- **1**: a setup failure (an unknown `--model` provider, an unknown
  `--resume` id), with nothing on stdout and an ANSI-coloured banner on
  stderr whatever the terminal
- **101**: a panic
- **130 and 143**: a signal

`total_cost_usd` is `0.0` for a model maki has no price for, and maki's
accumulator skips unpriced turns, subagents included. A priced probe
(`openai/gpt-5.5`) reported a cost; the free router reported `0.0`. The
OpenAI-compatible provider never reads the response's `model`, so
`message.model` is the requested model.

## Sessions and stopping

maki saves a session once it holds a message, after it has connected to
the model provider: a first turn that failed on an API error is saved and
resumes (probed). maki also holds its own per-session lock for the whole
run (`SessionClaim`). Sessions are under `maki/sessions/` in
`XDG_STATE_HOME`, ignored when not absolute, else in `$HOME/.local/state`
(`maki-storage/src/paths.rs`, not probed). No variable of maki's own moves
them alone, so a profile may set neither.

The first SIGINT or SIGTERM cancels the turn, tears down what its tools
started, prints a `cancelled` result (`is_error: true`) with the text so
far, and exits 130 or 143; a second exits at once (`src/interrupt.rs`).
maki installs that handler after reading stdin and before printing `init`.
Probed mid-turn through OpenRouter (`openrouter/free` and
`nvidia/nemotron-3.5-super-vl:free`): both signals produced the cancelled
result at once, and the session resumed and answered.

A signal maki inherits as ignored stays ignored. A non-interactive shell
starts a background job with SIGINT ignored, so a shell-backgrounded maki
ran its whole turn through a SIGINT; that is why the signal probe is
Python.

## Prompt cache lifetime

The host serving the model sets a prompt cache's lifetime, and maki's host
varies with `--model` (OpenRouter, DeepSeek, Moonshot and others each set
their own). No per-harness `stale_cutoff` can be right for every maki
session, so maki uses the general one.

## Upstream patches worth sending

These maki changes would fix gaps `hrafnar` works around or can't report:

1. `--effort` sets the session's thinking level, and a resumed headless
   session takes its stored level unless `--effort` overrides it.
2. Read the response's `model` into the assistant event, so a served model
   can be reported.
3. Malformed tool-call JSON on the OpenAI-compatible path is replaced with
   `{}` and the tool runs with empty arguments; it should go back to the
   model as an error. This hits open models hardest.
4. A flag on the cost saying whether every turn was priced.
5. Honour `--settings` (accepted and ignored today) for its
   `permissions.allow` and `permissions.deny` lists, mapping `Bash(cmd *)`
   onto `bash` rules for that run only. Every place maki reads permission
   rules from is a file in the operator's config or the checkout, so
   `hrafnar` cannot grant a run the commands it needs without writing one.
6. A denial list on the `-p` `result`, with every refused call in it, those
   inside `batch` and `code_execution` too. Tool-result text can't prove
   them all.
