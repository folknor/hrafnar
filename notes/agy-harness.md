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
93. codex's ledger cannot reconcile a span in which codex reset its
    counters: `ledger.rs` `Counters::since` is `None` when any counter
    fell, and core's `fill_to_context_window` (on `ContextWindowExceeded`,
    during compaction or sampling) zeroes them, so such a span reads
    partial even with every `token_usage_record` read. Not probed live.
85. codex's turn count is still counted from the captured head of stdout
    (`rollout::stream`), always `Some`: a completion past the 64 MiB capture
    cap or the drain cutoff makes the count low but reported as known.
    `ExecUsage` already sees every line live and knows when it saw the
    whole; the count could move there and go unknown on a partial view,
    which would revise the ruling that codex's count is always known and
    the `Digest::turns` doc in `result.rs`.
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
90. A grok result's `usage`, `num_turns` and `total_cost_usd` are projected
    from the process's own prompt ledger, and background wake prompts that
    grok runs inside one process may not be billed into that result (the
    source review of grok-build suggested so; not probed). If they are not,
    a digest reported as exact undercounts that process's spend, and
    `GrokTurn::absorb` cannot recover it. A probe of a run that backgrounds
    a command and ends its turn, comparing the result's usage with grok's
    own session record, would settle it.
94. Two durable statements read as if a codex exec is always one turn.
    `reference/codex.md` ("Interrupting a run") says "an exec run is a
    single turn", and the `/goal` comment in `src/prompt.rs` says a goal
    does nothing headless. On 0.178 exec follows goal turns rooted in its
    prompt (`finish_turn`, 30 s wait for the next turn), and the goals
    feature is on by default with goal tools the model can call, which
    hrafnar does not disable. The slash form is still not parsed, but a
    multi-completion exec is possible. No recorded codex invocation has
    completed more than one turn, so it is unprobed.
95. While exec waits for the next goal turn, it drops every notification
    unprocessed, and token-usage updates count only for the current turn
    id. If no next turn is adopted and the goal goes inactive without an
    error, spend reported in that window reaches no `turn.completed`, so
    the sole completion's usage can be low while still reported as exact.
    Read from codex source only, not probed.
96. Small codex stream leftovers. `ExecUsage` reads four of exec's five
    counters (`cache_write_input_tokens` is ignored), and the comment in
    `rollout::stream` calling non-JSON lines "Plain-text log line (codex
    ERROR/WARN, apply_patch dump)" is stale, since exec stdout is JSONL
    only on 0.178.
