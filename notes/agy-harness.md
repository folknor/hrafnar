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

63. Inside agy's terminal sandbox under the workspace-write flags, a
    `touch ../out/late.txt` into an existing directory outside the roots
    failed with "No such file or directory", not "Read-only file system"
    (capture 1749068). The sandbox may hide paths outside the roots rather
    than mount them read-only, so `reference/agy.md`'s "the rest of the
    filesystem is read-only" may be imprecise. Unverified.

1. Whether a turn cut short by a signal always loses the cache, or only
   when it is cut before the prompt is cached.
3. Which commands `--dangerously-skip-permissions` still blocks.
26. A resumed agy process's own spend is unknown whenever its finished
    response steps are not the whole of it: hrafnar interrupted or stopped
    it, its result is not a `SUCCESS` with no finish reason, a seen
    response step lacks usage, it priced no response step at all, or the
    stream was not read whole with one result. A denial continuation
    that fails to start (`run_agy_process` returns `Err`) also clears the
    invocation's usage, though the earlier process's was exact. A cut
    response's spend is only in the result's running total. That covers
    a `hrafnar message` then `interrupt`, and also a denial continuation
    of a fresh run, which is a resume too. One such
    process makes the invocation's usage unreported; the turn count
    stays known. Differencing against the previous result, even within
    one invocation, is rejected (`AgyStream::own_usage` says why). Closing
    it needs agy to state a turn's own spend or the total it started from;
    neither `agy --help` nor `agy conversations list` does, at 1.5.32.
66. codex's digest usage is the latest `turn.completed` in the captured
    head of stdout (`codex/rollout.rs` `stream`), not in the live stream: a
    later completion past the capture cap or the drain cutoff, or a later
    completion line that does not parse (it goes to `log_lines`), leaves an
    earlier running total standing as the whole. Exact-or-unknown needs the
    live reader to account usage, or to invalidate the snapshot when an
    unobserved suffix could hold a later completion.
67. `Usage::from_parts` and `AddAssign for Usage` (`src/harness/result.rs`)
    add without overflow checks, so huge but valid counters wrap in release
    or panic in debug instead of making the usage unknown. Every adapter
    and the ledgers go through them.
