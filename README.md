# hrafnar

`hrafnar` is a command-line tool that hands a prompt to a fresh, headless AI
coding session and prints the answer. You pipe in instructions; it starts a
new session on Claude Code, Codex, Grok, maki or agy, and the agent reads
the code itself. Use it for code reviews, second opinions, and with a write profile,
for fixes.

Built with LLMs. See [LLM.md](LLM.md).

## Why fresh sessions

Every run starts a clean session. Reviving a long-lived session on a cold
prompt cache reprocesses its whole history, which only grows; a fresh session
costs about one review's worth of tokens. Each run prints its session ID, so
you can follow up with `hrafnar message ID` while the cache is still warm.

`hrafnar` is built to be driven by other agents as much as by people:

- All output is plain text, and the exit status says whether the run
  produced an answer.
- When a run ends, everything its agent started is torn down, and anything
  that survives is named.
- A running agent is steered with `hrafnar message`, never by killing
  `hrafnar`.

## Install

```sh
cargo install hrafnar
```

Or, from a checkout, `cargo install --path .`.

It drives whichever harnesses are on your `PATH`: `claude`, `codex`, `grok`,
`maki` or `agy`. `hrafnar list` shows which ones this host has, and whether
their versions are supported (`hrafnar man versions`).

## Quick start

Create the project config in your repository. It holds the project's audit
id, and can hold its archetypes:

```sh
cd /path/to/your/project
hrafnar init
```

Define profiles once, in the global config at
`~/.config/hrafnar/config.toml`. A profile is a tier of work with one entry
per harness that can serve it:

```toml
[_defaults]
profile = "review"
prefer = ["codex", "claude"]

[profiles.review]
comment = "Standard reviewer."
codex = { model = "gpt-6.2-sol", effort = "low", sandbox = "read-only" }
claude = { model = "opus" }
```

Give the project its archetypes, the priming prompts for each kind of
review, in its `.hrafnar.toml`:

```toml
[archetypes]
security = "You are a security expert for this project. Read the codebase."
bugs = "You hunt for edge cases and correctness bugs."
```

Then run it:

```sh
echo "look for auth boundary violations" | hrafnar -a security
echo "second opinion please" | hrafnar -a bugs --harness claude
echo "what's the worst of those?" | hrafnar message SESSION_ID
hrafnar list
```

`hrafnar list` shows the archetypes and profiles you can use here, with the
harness each profile would pick.

## Documentation

`hrafnar --help` is the complete short form. `hrafnar man` lists the longer
topics, which are the same pages as this repository's [docs](docs/). Good
places to start:

- **`run`**: a fresh run, from stdin to exit status
- **`profiles`**: profile fields and how a run picks its harness
- **`message`**: steering and continuing a session
- **`failures`**: what a failed run tells you, and what to do
- **`denials`**: what the count of refused tool calls covers

Changes that affect how you use `hrafnar` are in
[CHANGELOG.md](CHANGELOG.md).

## License

[MIT](LICENSE)
