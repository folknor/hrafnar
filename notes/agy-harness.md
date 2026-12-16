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
  Mode; `agy -p=/config` showed the saved `agentMode` `auto` and
  `enableTerminalSandbox` `false`.
- Rule syntax also has `mcp(server/tool)`; `unsandboxed(...)` is
  deprecated. A `toolPermission` mode `proceed-in-sandbox` approves
  commands inside the sandbox and asks for one that would leave it.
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
4. Whether a nested `hrafnar` run from agy's sandboxed shell reaches the
   broker: the shell must receive `HRAFNAR_BROKER` and be able to connect
   to the socket under hrafnar's data root. Unprobed.
5. Whether a `--settings` deny rule can confine agy's file tools to the
   project and roots in a `workspace-write` run without also denying the
   project. Unprobed; today they can create new files anywhere.
7. `src/cli.rs` help text still names harnesses by hand in several places
   (the sandbox and denial paragraphs), against the `render` rationale that
   hand lists drift. Agy was added to them by hand; no test covers them.
9. An interrupted agy turn prints no finished `agent_response` step, so its
   process reports no usage of its own and the digest says usage
   unreported for the whole invocation (`AgyProcess::absorb` makes one
   unknown process make the total unknown). Its spend is only inside the
   next `result.usage` running total, which the adapter never differences.
   Whether a later step or the stream carries the cut turn's usage is
   unprobed.
10. Two doc comments are misplaced or stale in the agy footprint. The
    `run_agy` doc block in `src/harness/agy.rs` is followed directly by the
    `///` lines of `struct StderrEnd`, so rustdoc attaches the whole block
    to `StderrEnd` and `run_agy` itself has no doc; move the block below
    the struct. The doc on `harness::settled_so_far` still says it gates
    only "before grok wakes the same session again", though agy's
    continuation loop uses it too.
11. `workspace-write` does not contain agy's shell: under `--mode auto
    --sandbox` a refused command was retried outside the sandbox and ran,
    with no denial (`reference/agy.md`, "Leaving the sandbox"). Candidate
    fix, unprobed: `--settings '{"toolPermission":"proceed-in-sandbox"}'`,
    which the changelog says asks before a bypass, so `-p` would deny it.
    Accept it only if, under it, ordinary sandboxed writes and `--add-dir`
    grants still work, a requested out-of-root retry leaves the fixture
    unchanged with a result of known shape, and a denied bypass matches the
    adapter's strict denial cut so the continuation carries the same policy
    and finishes the work. It is a change to the agy-2 mapping (no
    generated `--settings`) and needs that ruling revisited.
12. Permission facts in `reference/agy.md` observed with the prompt as a
    `-p` argument (modes, `.git` grant, `--add-dir`, missing roots,
    `--settings` rules, skip-permissions, the conversation race) have not
    been re-run on the stdin transport; `scripts/agy-probe.py repo` and
    `race` carry the recipes.
