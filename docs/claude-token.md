# The Claude token

This page covers the OAuth token claude can run on: the
`claude_token_command` that fetches one when claude's own login fails, what
happens when a message runs on another account, which sessions get a
`CLAUDE_CODE_OAUTH_TOKEN` you export, and where the token is removed
from what `hrafnar` prints and records.

## Fetching a token

Claude Code doesn't pass `CLAUDE_CODE_OAUTH_TOKEN` to the commands, hooks
and MCP servers it starts. If you export that token from a login shell, a
`hrafnar` started inside a Claude Code session you opened yourself launches
claude without it. That claude falls back to its own saved login and, if the
login has expired, fails after about 30s with "OAuth session expired and
could not be refreshed". `hrafnar` says when this happens.

`claude_token_command` fixes this. `hrafnar` runs it through `/bin/sh -c`,
from `$HOME`, with stdin closed and 60s to finish, at most once per `hrafnar`
process, and reads the token from its stdout. It must ask nothing on the
terminal, and what it leaves running, a daemon included, is ended with it.
A fresh run tries claude's own login first, so one synced global file serves
hosts that log claude in other ways.

Hosts that should use different accounts each set their own in the global
file: `claude_token_command` in a host's `[_hosts.HOST]` table is used on
that host instead of the one in `[_defaults]`, and `""` there runs none.
A host with no such key uses `[_defaults]`'s. `hrafnar list --all` shows
which one this host runs and where it came from. A session continued by
`hrafnar message` uses the command this host has when the message is sent,
so changing either table can continue it on another account (see "Messages
under another account").

`hrafnar` runs the command in two cases:

- **A fresh claude run fails to authenticate** before doing anything else:
  the model produced nothing, no tool ran, the whole output was read, the run
  ended on that failure, every process it started was torn down, and it had
  no credential of its own: no `CLAUDE_CODE_OAUTH_TOKEN` or
  `ANTHROPIC_API_KEY`, inherited or set in the profile's `env`. `hrafnar`
  then launches the run once more as a new session, with the token as
  `CLAUDE_CODE_OAUTH_TOKEN`. This is routine recovery, and `hrafnar` says
  nothing about it; the run's output is the replacement's once the
  replacement has reached claude, which shows when claude prints its first
  event or refuses the token. A replacement that never got that far (a
  wrapper that failed, a claude that died first) leaves the first
  attempt's refusal as the result, exit 8, and `hrafnar` says whether the
  replacement may have run. The failed
  attempt has ended, so its hold on the host's launch lock is released, and
  the retry takes the lock again, so any wait it prints is on other
  `hrafnar` launches. The retry holds the lock only until its claude has
  started, not for the 30s spacing a run's first launch holds it for.
  Startup hooks run again. The failed attempt stays in the audit log but
  not in `hrafnar sessions`.
- **`hrafnar message` continues a session created with the token**, such as
  the session the retry above started: the command runs up front, without
  trying claude's own login, and before a turn in flight is interrupted. A
  `CLAUDE_CODE_OAUTH_TOKEN` in `hrafnar`'s own environment is used instead,
  since claude reads that one anyway; the session still counts as created
  with the token. If the command isn't configured or gives no token,
  `hrafnar` refuses the message before interrupting or sending anything. A
  message that fails to authenticate is never resent, because its prompt
  may already be in the session; `hrafnar` says how to recover.

Once `hrafnar` decides to retry, `hrafnar interrupt` no longer targets the
failed attempt; stopping `hrafnar` itself still prevents the retry.

`hrafnar` passes the command's token only to that claude process. The
session's `credential` records that the command was used, and only when
claude accepted the token; each attempt's `auth_inputs` names the credential
variables it was given and where each came from, never a value.
`hrafnar sessions --launch` shows each attempt's inputs and whether
a replacement was selected. See `hrafnar man session-log`. The
command's own stderr goes to your terminal
unfiltered.

## Messages under another account

A message can reach claude with another credential than the session started
with: a token or API key from the profile's `env` is not carried to messages,
one you export can have come or gone, and you can have logged in elsewhere.
Claude can refuse to continue a session under another account or API key,
since that sends the whole conversation to it. `hrafnar` doesn't override the
refusal: the message fails with what claude said, and a turn it interrupted
stays interrupted.

Send the message again with the credential the session started with. To
continue on the new one instead, set `CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG=1`
in the environment of the `hrafnar` you send it from, or, inside a session
`hrafnar` launched, of the outermost one.

## Which sessions get the variable

`hrafnar` gives a `CLAUDE_CODE_OAUTH_TOKEN` from its own environment to claude
alone. A codex, grok, maki or agy session starts without it, so a claude its
agent runs directly, or through a nested `hrafnar` that has no socket to the
launching one (`hrafnar man nested`), has no token from there. The variable
can still reach such a session in these ways:

- **The profile entry's `env` sets it.** That value is passed on, for the run
  but not for messages to the session.
- **A shell startup file exports it.** Codex runs commands in a login shell
  by default, which reads that file again. To avoid this, don't export the
  token; set `claude_token_command` instead.
- **`$CODEX_HOME/.env` sets it.** Codex loads that file itself. Take the token
  out of it.

If codex itself has to hold the variable, keep it from the commands codex
runs with this in the entry's `config`. Hooks and `notify` programs still get
it, and a login shell can still export it again:

```toml
config = ['shell_environment_policy.exclude=["CLAUDE_CODE_OAUTH_TOKEN"]']
```

Codex refuses to start when `exclude` stands beside
`shell_environment_policy.filters`. In an entry that uses `filters`, write
`shell_environment_policy.filters.CLAUDE_CODE_OAUTH_TOKEN="exclude"` instead.

## Who can see the token

Keeping the variable from a process is no isolation: a command a session
runs may still be able to read the environment of a process that has it,
`hrafnar` included, as the sandbox and the system's permissions allow. A
nested `hrafnar` runs with the outermost `hrafnar`'s environment, so a claude
it starts gets a token set there, whatever harness the session that asked for
it runs on.

Whatever gave a claude run its token or `ANTHROPIC_API_KEY`, the command,
the profile's `env` or `hrafnar`'s own environment, `hrafnar` puts a
`<redacted ...>` mark in its place in what it takes from the run to print
and record: the answer, the errors and diagnostics claude gave, the refused
tool calls, the model names and the command lines of processes left at
teardown. A value shorter than 16 bytes, padding aside, is not looked for.
Neither is looked for in:

- your prompts, and the session id claude reports
- the transcript claude keeps, and so `hrafnar transcript`
- what `hrafnar` finds itself, such as a changed git hook's path
- records already on disk: nothing is rewritten

On other harnesses, only what `hrafnar` adds about a run is searched: the
command lines of processes it left, the provider's refusal text, and the
error and stderr excerpt of a run that never started a turn, and agy's
quoted error payload. Their answers are kept as the harness gave them.
