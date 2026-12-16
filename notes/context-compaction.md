# Context window and compaction: what claude and codex offer

Research toward profile keys for context size and compaction. Only claude
and codex are in scope. Claude facts come from the official docs at
code.claude.com and `claude --help`; codex facts come from the source in
`research/codex`. Nothing here has been checked by a real run yet: see
"Open questions" for the probes that would.

## Claude Code

### The window

Claude's "auto-compact window" is how full the context may get before it
compacts. It is the effective context size: with a 400K window the
conversation never grows much past 400K, whatever the model could hold.

- Current models (Fable, Sonnet 5+, Haiku 5.5, Opus 4.7+) hold 1M natively.
  Only the 4.6 models need a `[1m]` suffix.
- `auto` is a per-model default Anthropic tunes. It is being rolled out as
  near 400K on most current 1M models, headless `-p` runs included, so what
  `auto` means for a given account changes under us. Passing a window on
  every launch makes the behaviour fixed.
- Compaction fires a little below the window: about 367K for 400K, about
  967K for 1M.

Ways to set it, highest precedence first:

1. `CLAUDE_CODE_AUTO_COMPACT_WINDOW` env var. Beats the flag. Without a
   suffix it counts raw tokens (`200` is 200 tokens, raised to the 100K
   minimum). An operator's own value would silently override a profile, so
   hrafnar should strip it from claude launches.
2. `--autocompact <auto|tokens>`: `auto` or at least 100K (`200000`, `500k`,
   `1M`, or a bare 100 to 1000 read as thousands). Capped at the model's real
   window. One launch only, saves nothing, overrides every settings scope.
3. `modelSettings.<model>.autoCompactWindow` in settings (what
   `/autocompact` writes).
4. Top-level `autoCompactWindow` in settings, also passable per launch with
   `--settings '{"autoCompactWindow":200000}'`.

Subagents may lower their own window with `autoCompactWindow` in their
frontmatter; they use the lowest of that, the env var and the model window.

Other size knobs, none of them a general "set the window" setting:

- `CLAUDE_CODE_DISABLE_1M_CONTEXT=1` holds every model to 200K.
- `CLAUDE_CODE_MAX_CONTEXT_TOKENS` sets the assumed window only for model
  ids claude does not recognise, or together with `DISABLE_COMPACT`.
- `CLAUDE_AUTOCOMPACT_PCT_OVERRIDE` (1 to 100): trigger as a percentage.
  Avoid it: setting it at all makes the default window 1M on native 1M
  models.
- `CLAUDE_CODE_MAX_OUTPUT_TOKENS` caps output per request, not context.
- Haiku 5.5 is priced higher per token once a prompt passes 100K.

### Turning compaction off

- `DISABLE_AUTO_COMPACT=1` or the setting `autoCompactEnabled: false` stops
  automatic and idle compaction; manual `/compact` still works. A full
  context then ends the turn with `Prompt is too long`.
- `DISABLE_COMPACT=1` stops all compaction, `/compact` included.
- Idle compaction is separate (`idleCompaction` setting,
  `CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS`, default 200000) and can compact
  below the window.

### Compaction instructions

A `PreCompact` hook whose stdout becomes "instructions for the compaction
summary". They are added to Anthropic's own summarising prompt, in the slot
`/compact <focus>` fills; they do not replace it. The hook input carries
`trigger` (`manual` or `auto`) and `custom_instructions` (the `/compact`
argument, null on `auto`). Stdout is capped at 10,000 characters per hook.

Hooks can be passed per launch, so hrafnar needs no files in the project:

```
--settings '{"hooks":{"PreCompact":[{"matcher":"","hooks":[{"type":"command","command":"cat <instructions file>"}]}]}}'
```

- Exit code 2, or `"decision": "block"`, blocks compaction. A proactive
  compaction is skipped; one recovering from a context-limit error fails
  the request.
- `PostCompact` receives the generated summary as `compact_summary`, so
  hrafnar could record what each compaction kept.
- The docs also suggest a `# Compact instructions` section in CLAUDE.md.
  That is project-wide, not per launch.

### What we see

The transcript and stream carry a `system` record of subtype
`compact_boundary` with `compactMetadata.trigger` and
`compactMetadata.preTokens`; `src/entries.rs` already classifies it as
context. A run whose context refills right after each compaction fails with
`Autocompact is thrashing`, which hrafnar does not classify yet.

### Resume

Flags and env vars are read per launch, so they should apply to a
`--resume` launch too (inferred, not stated). A resumed session keeps its
saved model unless `--model` is passed again. A session resumed while past
400K runs at a 1M window until it compacts; whether an explicit window
overrides that is untested.

## Codex

### The window and the trigger

All of these are top-level `config.toml` keys, settable per launch with
`-c key=value` (`codex-rs/core/src/config/mod.rs`). No env var was found.

- `model_context_window` (tokens): replaces the model's catalog window,
  silently clamped to the model's `max_context_window`
  (`ModelInfo::with_config_overrides` in `models-manager/src/model_info.rs`).
- `model_auto_compact_token_limit` (tokens): the trigger. Unset means 90% of
  the window; set means `min(value, 90% of window)`, so it can only lower
  the trigger (`ModelInfo::auto_compact_token_limit` in
  `protocol/src/openai_models.rs`).
- `model_auto_compact_token_limit_scope`: `total` (default) or
  `body_after_prefix`, which counts only growth after the prefix carried
  through compaction.
- `model_post_turn_compact_threshold_percent` (0 to 100, default 0 = off):
  compact at the end of a turn past that share of the usable window.
- `[features.async_compaction]` with `model_async_compact_threshold_percent`
  for background compaction.

Catalog windows (`models-manager/models.json`): most models 272K, raisable
to 872K; gpt-6.2-sol and gpt-6.1-sol/terra 500K of 872K; gpt-5.5 and
gpt-daybreak-red-latest cannot be raised. A catalog
`effective_context_window_percent` (default 95) is a hard cap no config
reaches: hitting it forces compaction.

The two harnesses set the same idea differently. Claude compacts about 33K
below its window; codex at 90% of its window. "Window size" means the same
thing in both.

### No off switch, no manual trigger

Compaction cannot be disabled: the 90% trigger and the 95% hard cap always
apply once a window is known. Core has a manual compaction op
(`Op::Compact`), but `codex exec` exposes no way to send it.

### Compaction instructions

`compact_prompt` (inline) or `experimental_compact_prompt_file` (path)
replaces the built-in `SUMMARIZATION_PROMPT` entirely, but only on the
local compaction path (`run_compact_task_inner_impl` in
`core/src/compact.rs`), the one place `compact_prompt` is read.

Providers that support remote compaction do not take that path. The
OpenAI provider, Azure Responses, GCP and Bedrock default to
`RemoteCompactionSupport::V2` (`ProviderCapabilities::from_config` in
`model-provider/src/capabilities.rs`). There the request is the history plus
a `compaction_trigger` item that has no fields at all (`CompactionTrigger {}`
in `protocol/src/models.rs`), and the provider writes the summary with its
own prompt. So on a normal OpenAI-backed run, compaction instructions are
impossible and `compact_prompt` is silently ignored. A provider configured
with `capabilities.remote_compaction = "unsupported"` compacts locally and
honours it.

### What we see

`codex exec --json` drops the compaction item (`ContextCompaction` maps to
nothing in `exec/src/event_processor_with_jsonl_output.rs`), so compaction
shows only as token totals resetting, which `src/harness/codex/rollout.rs`
already tolerates. Whether the rollout file records a compaction is
unchecked.

### Resume and subagents

Every `codex exec resume` is a new process that builds its config afresh,
so `-c` should apply on resume (inferred, unverified). Codex subagents and
guardian review sessions reset both `model_context_window` and
`model_auto_compact_token_limit` to unset (`core/src/agent/child_config.rs`,
`core/src/guardian/inference.rs`), so a profile's values never reach them.

## Built

`context_window` on claude and codex profile entries (`harness::ContextWindow`).
Claude gets it as `CLAUDE_CODE_AUTO_COMPACT_WINDOW` in the child's env, not
`--autocompact`: the env var ranks highest, so setting it also overrides an
operator value without stripping anything, the way `prompt_cache_ttl`
works. Codex gets `-c model_context_window=N`. Recorded on every row and
inherited by messages. 400000 gives compaction at about 92% on claude and
90% on codex.

## Parked

- **`compaction_hint`**: claude only, a `PreCompact` hook in `--settings`
  whose stdout is added to Anthropic's summarising prompt. hrafnar would
  write the text into the run directory and the hook would `cat` it,
  reapplied on every message. Codex entries would reject it: on remote
  compaction it cannot reach the provider. Parked because nobody needs it
  yet, and whether `PreCompact` stdout shapes an `auto` compaction is
  unverified.
- Optional codex-only trigger key (`model_auto_compact_token_limit`).
- "Compaction off": claude only (`DISABLE_AUTO_COMPACT=1`); codex has none.

## Open questions

Unprobed; a probe is expensive to run, so these wait for evidence from real
runs:

- Claude: does a `--resume` launch honour `--autocompact`, including for a
  session already past 400K?
- Claude: does `PreCompact` stdout shape an `auto` compaction, and what does
  `PostCompact`'s `compact_summary` show?
- Codex: does `-c model_context_window` apply on `exec resume`?
- Codex: does the rollout file record a compaction?
