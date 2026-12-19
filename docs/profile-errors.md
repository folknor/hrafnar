# Profile errors

This page lists every error a profile can produce when the config loads or
a run launches, why, and the fix. The fields themselves are in
`hrafnar man profiles`.

## Refusals and the fix
Each row below is an error a profile can produce at load or launch:

| What you see | Why | Fix |
|---|---|---|
| `no harness entry` | The profile has only a `comment`, or nothing | Add an entry, `HARNESS = {}` for defaults |
| `unknown key 'KEY'` in `[profiles.NAME]` | Not `comment`, `nested` or a harness | Move an entry field under `[profiles.NAME.HARNESS]`; fix a typo |
| `does not honour 'FIELD'` | The entry's harness ignores that field | Remove the field and configure the harness itself |
| `agy model 'MODEL' is not offered` | An agy model other than the three `hrafnar` offers | Pick one of them, or remove `model` |
| `writable_roots are not honoured at this sandbox level` | Roots on a level other than `workspace-write` | Remove the roots or set that level |
| `'prompt_cache_ttl' is a claude setting` | The TTL on another harness's entry | Remove it from that entry |
| `set the prompt cache TTL once` | Both `prompt_cache_ttl` and `env.CLAUDE_CODE_PROMPT_CACHE_TTL` | Keep one |
| `'context_window' is a claude and codex setting` | The window on a grok, maki or agy entry | Remove it from that entry |
| `'context_window' for claude must be at least 100000` | A claude window below claude's minimum | Raise it |
| `set the context window once` | Both `context_window` and `env.CLAUDE_CODE_AUTO_COMPACT_WINDOW`, or a raw codex `model_context_window` | Keep one |
| `'claudemd' is a claude setting` | `claudemd` on another harness's entry | Remove it from that entry |
| `hrafnar sets VARIABLE itself` | A variable `claudemd` sets, in a claude entry's `env` | Remove it; `claudemd = []` reads none |
| `would not reach a message` | `FORCE_PROMPT_CACHING_5M` in a claude entry's `env` | Set `prompt_cache_ttl` instead |
| `claudemd entry` or `claudemd file` | A `claudemd` path that does not expand, or a file that cannot be read | Fix the path or the file |
| `the claudemd files come to more than` | The files and their imports exceed one argument | Name fewer files |
| `config override 'KEY' must be a string` | The last raw `model` or `model_reasoning_effort` isn't a string | Quote its value or remove it |
| `defined in both` | The project redefines a global profile | Rename the project's profile |
| `has no HARNESS entry` | `--harness` names a harness the profile lacks | Pick one of the listed harnesses |
| `several installed harnesses` | Nothing orders the installed entries | Pass `--harness` or set `[_defaults].prefer` |
| `none of its harnesses ... is installed` | No entry's harness is on this host | Install one, or pick another profile with `-p` |
| `is set in this HARNESS entry's env` | It moves claude, maki or agy sessions where no message finds them | Remove it, or set `HOME` for `hrafnar` itself |
| `CLAUDE_CONFIG_DIR is set` | `hrafnar`'s own environment has it; a message could not find the session | Unset it |
| `HOME ... is not valid UTF-8` | Claude cannot represent it; its session could not be found | Run `hrafnar` with a UTF-8 `HOME` |
