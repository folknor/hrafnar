# Starting a fresh run

This page covers a run: `hrafnar` with no subcommand, which sends your
instructions to one new session on one harness. It explains the input, the
archetype and profile flags, how concurrent runs are spaced, the dry run,
the output, auto-resume, the exit status, and running `hrafnar` from
inside a session.

```sh
echo "instructions" | hrafnar -a ARCHETYPE -p PROFILE --harness HARNESS
```

Every run starts a fresh session, and nothing from an earlier run is
carried over. If the new session needs context, state it in the
instructions. To continue an existing session while its cache is warm, use
`hrafnar message ID` instead (see `hrafnar man message`).

## Instructions on stdin

Your instructions come on stdin, and a run needs them. The limit is 20000
bytes; a longer input is refused before anything launches. A pipe and a
heredoc are the same to `hrafnar`:

```sh
hrafnar -a security <<'EOF'
Audit the session handling in src/auth.
EOF
```

Quote the heredoc delimiter (`'EOF'`), so the shell leaves `$`, backticks
and backslashes in the text alone. Bare `hrafnar`, with no arguments and
nothing on stdin, prints its help and exits 2. With any argument given,
empty stdin is an error instead, exiting 1.

## Priming with an archetype

An archetype is a named prompt from the config that primes the session. With
`-a NAME`, `hrafnar` sends the archetype's prompt, a blank line, then your
stdin. The flag takes these forms:

- **No `-a`**: stdin is sent unchanged, and the run is recorded under the
  archetype name `bare`.
- **`-a bare`**: the same unprimed run, whether or not the config defines
  `bare`.
- **`-a security`**: the `security` archetype's prompt, then stdin.

An archetype whose prompt is empty or whitespace sends stdin unchanged, with
no blank line in front. `-a` takes one name: a comma-separated list is
refused, because one run is one session. An unknown name is an error that
lists the configured archetypes.

## Choosing the profile and harness

The profile decides the model and settings, and it holds one entry per
harness (see `hrafnar man profiles` for its fields). The run takes `-p NAME`,
else `[_defaults].profile` from the config. With neither, or with a profile
no config file defines, the run errors before launching.

The run then picks one of the profile's harness entries: `--harness NAME`
when given, otherwise the order `hrafnar man profiles` sets out. One that
isn't installed, or whose version isn't supported (`hrafnar man versions`),
fails the run before anything launches. `hrafnar list` marks the harness a
plain `-p NAME` would pick on this host.

## The harness's environment

The harness process gets `hrafnar`'s own environment, but only claude gets
`CLAUDE_CODE_OAUTH_TOKEN` from it (`hrafnar man claude-token`). These go on
top, each over the one before:

- a few variables `hrafnar` sets to steer the harness, such as claude's
  shell command limit (`hrafnar man limits`)
- the profile entry's `env`
- for claude, the profile's `prompt_cache_ttl` and `context_window`,
  `CLAUDE_CODE_DISABLE_CLAUDE_MDS` (`1` with a `claudemd` list, `0`
  without, see `hrafnar man instructions`), and a `claude_token_command`
  token
- `PWD`, always the project root, and the variable that relays a nested
  `hrafnar` to this one

The harness decides what the commands its tools run get. Claude passes on
everything but `CLAUDE_CODE_OAUTH_TOKEN`; codex everything but a few
variables of its sign-in machinery, so an `OPENAI_API_KEY`, `CODEX_API_KEY`
or `CODEX_ACCESS_TOKEN` does reach its commands. A
`shell_environment_policy` in a codex entry's `config` can leave out more.
Both add their own, such as the session ID, and neither sandbox clears the
environment.

Beyond what agy's shell gets for a nested `hrafnar` (`hrafnar man nested`),
nothing is promised of what agy, grok or maki pass on.

## Running several sessions at once

One run is one session. For several archetypes or profiles, start several
`hrafnar` calls side by side, each with the same stdin.

Runs on one host share a launch lock, `/tmp/hrafnar.lock` whatever `TMPDIR`
says, so calls you start together reach their harnesses 30s apart. Each run
holds it for 30s after it launches, or until it ends if that comes sooner,
so a long run delays no other by more than that. A run that waits prints
`Waiting for the hrafnar launch lock` and then how long it waited. SIGINT
or SIGTERM ends this wait, or the one for stdin, and launches nothing.

`--launch-spacing-secs N` makes a run hold the lock for N seconds instead of
30. It sets the gap after that run, not the run's own wait, so to start a
batch closer together, pass it to every call. With 0 the next run launches at
once. Launches packed closer together are likelier to hit a provider's rate
limits.

## Previewing with a dry run

`--dry-run` prints the assembled prompt on stdout and launches nothing. It
still reads stdin and resolves the archetype, profile and harness, so it
fails on the same configuration errors a real run would. On stderr it
names:

- the config files searched
- this host's name
- the chosen harness and its profile table

Whatever a real run would refuse before its harness starts gets a warning,
not an error: a harness that isn't installed or whose version isn't
supported, a `claudemd` entry or file that can't be read, the environment
claude is refused in, and a `nested = "required"` profile whose broker can't
start (the dry run binds one to find out, which creates its directory in
`hrafnar`'s data directory, and lets it go at once). A dry run exits 0.

## Reading the output

A run prints these, in order:

1. A `--- HARNESS ---` header.
2. `session: ID`, when the harness created a session.
3. A digest, always for codex, claude, maki and agy; a grok run omits it
   when it captured a clean answer and exited 0. `hrafnar --help` lists
   its fields.
4. The response.
5. For an interrupted run, the `hrafnar message` command that continues it,
   or, when the session can't be continued (`hrafnar man message`), why not.
6. Anything the run left running (see `hrafnar man left-running`).
7. A `runtime:` line.

The runtime is wall clock from the moment `hrafnar` started, so it includes
the wait for stdin and for the launch lock. A run that fails before its
harness produces a turn prints the header and the error on stderr instead.

## Auto-resume after a codex death

A codex run that dies mid-turn without a final answer is resumed once,
straight away, in the same session with the same profile. The resume
prompt is a short nudge to finish.

`hrafnar` then reports one attempt, chosen like this:

- **The resume answered**: its answer is reported, prefixed with
  `(auto-resumed after the initial run died without a final answer)`.
- **The resume was interrupted**: the resume is reported, so its continue
  command is shown.
- **The provider refused the resume**: the refusal is reported, with its
  exit status (8 or 9). The original death keeps its own record.
- **Otherwise**: the original death is reported.

A run is never auto-resumed when it was interrupted, when its harness stated
why it failed, when the provider refused it (exit 8 or 9), or when its
teardown left processes running.
Provider refusals print a `blocked:` digest and follow-up advice even
when the harness established no turn. If a refusal follows possible
work, check its effects before replaying. See `hrafnar man failures`
for the digest and quota reset lines.

## Exit status

The exit status is the run's contract with the script or agent that started
it:

- **0**: the run produced an answer or confirmed a tool-requested finish
  (`hrafnar man nested`), and nothing it started is still running. A dry
  run also exits 0.
- **1**: the run produced no answer, or `hrafnar` could not verify the
  answer. This covers a run that died, stalled, stated a failure or was
  interrupted, and any error before launch. An interrupt keeps 1 even when
  the provider had also refused the run. It also covers an answer that
  could not be written to stdout, a full disk say: the turn ran and was
  recorded, so read it with `hrafnar sessions ID` rather than sending it
  again. A reader that closes the pipe early (`| head`) changes nothing.
- **2**: invalid arguments, or bare `hrafnar` with nothing on stdin.
- **3**: something the run started was left running, or its teardown could
  not be confirmed. This outranks 1, because those processes may still be
  changing the tree, so check them before retrying.
- **7**: its `--deadline-secs` passed first (`hrafnar man deadline`). This
  outranks 8 and 9 when the deadline is why there is no answer.
- **8**: the provider refused the run's sign-in, as the harness itself
  reported it: sign in again, or differently.
- **9**: the provider refused the run on usage or plan limits, as the harness
  itself reported it. Some limits never reset, so waiting is not always the
  answer.
- **128 plus the signal number**: `hrafnar` was stopped by a signal.

A failed run still prints its session ID when the harness created one, so
you can inspect it with `hrafnar sessions ID` or continue it with
`hrafnar message ID`.

## Running hrafnar from inside a session

A session `hrafnar` launched can run `hrafnar` itself, and the command
behaves as if you had typed it. It gets the environment of the outermost
`hrafnar`, not of the tool call that ran it; it ends when the session's turn
ends; and calls nest at most four deep, eight at once. The full rules are in
`hrafnar man nested`.

## Long runs

A run can take hours, and the harness you call `hrafnar` from may stop the
call at a time limit, which `hrafnar man limits` gives for each. That signals
`hrafnar`, which ends the turn and records the session so you can continue
it. `hrafnar man signals` covers what a signal does, and
`hrafnar man message` how to steer a running agent without stopping
`hrafnar`.
