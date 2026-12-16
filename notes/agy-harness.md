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
84. codex exec 0.178.0 (upstream 3192d64f37, in the rust-v0.178.0 tag)
    changed `turn.completed` usage from the thread's running total to a
    per-exec accumulator of positive deltas that starts at zero, so the
    first completion of an exec still carries the whole running total.
    `codex/rollout.rs` `ExecUsage` therefore trusts exactly one completion
    and reports several as unknown. Two residues: (a) the accumulator adds
    every rise after a compaction reset (100, 20, 30 reports 110, not 30),
    so "a codex digest's tokens are the session's running total"
    (`docs/session-log.md`, `docs/usage.md`, `docs/tree.md`, `kind.rs`,
    `codex/ledger.rs`) is approximate under compaction, as it already was
    under the old emitter (30, not the session's spend); (b) a goal run
    with several completions now always reads unreported, where a sum
    would be exact on 0.178.0 if hrafnar knew the codex version at digest
    time (it probes it only for incidents).
85. codex's turn count is still counted from the captured head of stdout
    (`rollout::stream`), always `Some`: a completion past the 64 MiB capture
    cap or the drain cutoff makes the count low but reported as known.
    `ExecUsage` already sees every line live and knows when it saw the
    whole; the count could move there and go unknown on a partial view,
    which would revise the ruling that codex's count is always known and
    the `Digest::turns` doc in `result.rs`.
86. `Digest::usage`'s doc in `src/harness/result.rs` still names codex's
    unknown case as "latest `turn.completed` had no readable usage, or none
    came"; codex usage is now also unknown when the stream was not read
    whole, codex exited nonzero, or it completed more than one turn
    (`rollout::ExecUsage`). Doc-only; result.rs was another agent's file.
69. `reference/agy.md` and `docs/limits.md` are less precise than the
    long-command captures (1684129, 1692617, 1749068). (a) The step-type
    list says `system_message` was "seen on resume"; it also appears on a
    fresh run, waking the model after a background command. (b) In every
    capture the interim "running in the background" `agent_response`
    (index after the tool's) is printed after the tool step's DONE line;
    the stream has no timestamps, so whether agy holds step lines until the
    tool settles is undecided, while the reference narrative reads as if the
    interim line came first. (c) Daemon commands (`IsDaemon`) are a separate
    class in the changelog (headless runs leave them running or end them
    with the run), and `docs/limits.md` ("the headless run waits for it")
    does not distinguish them. Unverified; a daemon probe would settle (c).
81. `Served::scrubbed` in `src/harness/result.rs` can collapse distinct
    model names to the same redacted key. Collecting the redacted pairs
    into the ledger map then drops one model's spend while preserving the
    ledger's completeness flag. Decide how the ledger should account for
    models whose names collide after credential redaction.
