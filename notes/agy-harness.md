# agy (Google Antigravity CLI) as a harness

Research left over from adding agy. Everything the adapter rests on, and
the probes that re-test it, is in `reference/agy.md`; this note keeps only
what the code does not use yet, and the open questions. Read against agy
1.5.32.

## Unused surface, from the changelog

- `--model` hard-fails in `-p` when it can't resolve, listing models.
  `--effort` takes none to max (hrafnar refuses effort: agy's model ids
  fuse it). `--agent` with an unknown name exits 1.
- `--json-schema` must have an object root, else exit 1 at startup.
- `-c` resumes the most recent conversation; an unknown `--conversation`
  id exits non-zero with `conversation "<id>" not found` before creating a
  session.
- The changelog says headless runs default to Auto where the terminal
  sandbox works (Linux needs unprivileged user namespaces; AppArmor may
  block them), else Default. A probe saw `init.permission_mode`
  `request-review`, which is the `toolPermission` setting, not the Agent
  Mode; `agy -p=/config` showed `agentMode` `auto` (the default since 1.5.7; no
  `settings.json` was saved on that host) and
  `enableTerminalSandbox` `false`.
- Rule syntax also has `mcp(server/tool)`; `unsandboxed(...)` is
  deprecated.
- Context: workspace `AGENTS.md`, `GEMINI.md`, `.agents/rules/*.md`, global
  rules under `~/.gemini/` and `~/.gemini/config/`, each cut at 24 KB.
  Custom agents live in `.agents/agents/`.
- `/model` without a turn: the default is `gemini-4-neon-high`; ids run
  `gemini-4-neon-low` to `-xhigh`, and the plan also lists Carbon,
  Hydrogen, Orchestrator variants and Claude Opus and Sonnet 5.5. hrafnar
  offers only neon low, medium and high (the user's ruling).
- Quota: `agy usage --output-format json`, no turn spent, gives two groups
  (Gemini; Claude and GPT), each with a weekly and a 5-hour bucket of
  `remaining_fraction` and `reset_time`, charged by token cost.
- The base prompt was about 12.4k input tokens.

## Open

1. Whether a turn cut short by a signal always loses the cache, or only
   when it is cut before the prompt is cached.
3. Which commands `--dangerously-skip-permissions` still blocks.
13. Whether a `toolPermission` saved in the operator's agy settings files
    overrides the `--settings` one `workspace-write` passes. No changelog
    line, doc or binary string states the order. Settling it costs no turn
    but needs the operator's approval to edit their agy settings (an
    implementer's write was refused by the permission system, and a
    substitute `HOME` starts agy's Google sign-in, so is not an option):
    save `"toolPermission":"request-review"` in
    `~/.gemini/antigravity-cli/settings.json`, keeping its other keys, then
    run `agy --mode accept-edits --sandbox -p=/config --output-format json`
    (must report `request-review`) and the same with `--settings
    '{"toolPermission":"proceed-in-sandbox"}'`, then restore the file.
    Record the agy version. If the saved value wins, confirm it on the
    stream path (`init.permission_mode`, and agy's log line `CLI settings
    initialized: ... toolPermission=`) before changing anything; a fix
    would then belong before the prompt is sent, not a warning after.
21. A nested `hrafnar` call from agy's shell is bound by agy's own limit
    on one command's runtime (`docs/limits.md`: agy sets its own); the
    value, and what agy does to the command when it runs out, are
    unrecorded.
26. An interrupted agy turn on a resumed conversation (a `hrafnar message`
    then `interrupt`) still reports usage unreported: the cut response's
    spend is only in the result's running total, and hrafnar does not
    know the total the resume started from. A fresh conversation's
    interrupted result is now exact. Closing it needs a baseline agy
    states, not one hrafnar stores, since the conversation can be advanced
    outside hrafnar.
27. `render_usage` (`src/harness/output.rs`) prints `turns: unreported`
    whenever usage is unreported, but agy's `turns` (the result count) is
    known then. `Digest::usage_unreported`'s doc now says so.
