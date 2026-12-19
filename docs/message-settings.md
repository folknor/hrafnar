# What a message inherits

`hrafnar message` sends stdin as-is: no archetype prime and no profile, so it
takes no `-a`, `-p` or `--harness`. The session keeps the settings recorded
for it, and `hrafnar` announces most of them as it starts:

- the harness
- the sandbox level, for example
  `sandbox: workspace-write (inherited from the session record)`
- the model and effort
- the writable roots, as `hrafnar man sandbox` describes
- for codex and grok, the `CODEX_HOME` or `GROK_HOME` it was stored under
- for claude, the `claude_token_command` credential, when the session was
  created with one
- for claude, the profile's `prompt_cache_ttl`, over any value in the
  message's own environment
- for claude and codex, the profile's `context_window`, over any value in
  the message's own environment
- for claude, the `claudemd` files, by the paths the session recorded,
  read again for each message (`hrafnar man instructions`)

A maki session records no effort. Maki resumes at the thinking level its own
config sets, else the one it last used anywhere on the host, not necessarily
the one the session ran at. An agy session records no effort either: agy's
effort is part of the model, which the session keeps.

The session record has env names but no values, and no codex `config`
overrides. So a follow-up runs without the profile's `env` and `config`
entries, apart from the home above. A session that relied on one, such as a
custom endpoint, loses it.

A message taken by the run in flight runs in that run's environment. A
message `hrafnar message` continues itself gets the environment of the
`hrafnar message` that sends it, built as `hrafnar man run` describes, not
the environment the session was started with. To give that turn the same
variables, send the message from an environment that has them. That doesn't
work for `CLAUDE_CODE_OAUTH_TOKEN`, which only claude gets from there
(`hrafnar man claude-token`). A message sent from inside a session is
relayed, and runs with the environment of the `hrafnar` that launched that
session.
