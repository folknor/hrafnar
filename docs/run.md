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

agy's shell, under `workspace-write`'s sandbox too, receives what a nested
`hrafnar` needs: `HRAFNAR_BROKER`, the launching `hrafnar`'s socket, when
that `hrafnar` has one; `HRAFNAR_WORKER_RUN`; and `HRAFNAR_CONFIG_FILE`
when the config is pinned. Nothing more is promised of what agy, grok or
maki pass on.

## Running several sessions at once

One run is one session. For several archetypes or profiles, start several
`hrafnar` calls side by side, each with the same stdin.

Runs on one host share a launch lock, `/tmp/hrafnar.lock` whatever `TMPDIR`
says, so calls you start together reach their harnesses 30s apart. Each run
holds it for 30s after it launches, or until it ends if that comes sooner,
so a long run delays no other by more than that. A run that waits prints
`Waiting for the hrafnar launch lock` and then how long it waited. SIGINT
or SIGTERM ends the wait at once and launches nothing.

## Previewing with a dry run

`--dry-run` prints the assembled prompt on stdout and launches nothing. It
still reads stdin and resolves the archetype, profile and harness, so it
fails on the same configuration errors a real run would. On stderr it
names:

- the config files searched
- this host's name
- the chosen harness and its profile table

A harness a real run would refuse gets a warning, not an error. A dry run
exits 0.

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
6. Anything the run left running (see `hrafnar man failures`).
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
- **Otherwise**: the original death is reported.

A run is never auto-resumed when it was interrupted, when its harness stated
why it failed, or when its teardown left processes running.
`hrafnar man failures` explains each of those outcomes.

## Exit status

The exit status is the run's contract with the script or agent that started
it:

- **0**: the run produced an answer, and nothing it started is still
  running. A dry run also exits 0.
- **1**: the run produced no answer, or `hrafnar` could not verify the
  answer. This covers a run that died, stalled, stated a failure or was
  interrupted, and any error before launch. It also covers an answer that
  could not be written to stdout, a full disk say: the turn ran and was
  recorded, so read it with `hrafnar sessions ID` rather than sending it
  again. A reader that closes the pipe early (`| head`) changes nothing.
- **2**: invalid arguments, or bare `hrafnar` with nothing on stdin.
- **3**: something the run started was left running, or its teardown could
  not be confirmed. This outranks 1, because those processes may still be
  changing the tree, so check them before retrying.
- **128 plus the signal number**: `hrafnar` was stopped by a signal.

A failed run still prints its session ID when the harness created one, so
you can inspect it with `hrafnar sessions ID` or continue it with
`hrafnar message ID`.

## Running hrafnar from inside a session

A session `hrafnar` launched can run `hrafnar` itself: start a run,
message or interrupt a session, anything you can type. A sandboxed
session can't start a harness on its own, so when the nested call reaches
the launching `hrafnar`'s socket, that `hrafnar` runs the command for
it, outside the session's sandbox, with the same arguments and
directory, on the call's own stdin, stdout and stderr: it reads the
instructions itself, with the same limits and errors, its output arrives
as it is written, and a failure to write it is the command's own, so
its launch records it. The session's `hrafnar` exits with the command's
status. The command behaves exactly as if you had typed
it: the same profiles, sandboxes and writable roots, and `-C` works. A run
started this way is recorded like any other. An agy entry without
`sandbox` runs on agy's own settings, which can hide that socket from
agy's shell; the nested call then fails `cannot reach the hrafnar that
launched this session` (`hrafnar man sandbox`).

A run whose socket can't start warns and runs on; a nested call in it runs
inside the sandbox with no parent recorded. A profile with
`nested = "required"` fails such a run instead, with exit 1, before the
harness starts, and so does a message that could continue its session,
which delivers nothing. Its launch records why (`hrafnar man launches`).

It gets the environment of the `hrafnar` that launched the session, not that
of the tool call that ran it. A variable set where the outermost `hrafnar`
started therefore reaches every `hrafnar` in the tree, and their harnesses
as "The harness's environment" above says. One that only a tool call set, or
only a profile's `env` gave a session, does not reach the nested command.
Pass it in the instructions or set it in the nested run's own profile
instead.

The command runs as a job of its own, outside the call's process group,
with the process settings of the `hrafnar` that launched the session
rather than the call's: its resource limits and umask. On a terminal with
`stty tostop` set, writing to it can stop the command where a direct call
in the foreground would not; harness tool calls have no terminal.

When a session's turn ends, the `hrafnar` commands it started end too:
their jobs get a SIGINT, as Ctrl-C would send, which ends their turns and
records them, then SIGTERM and SIGKILL if they do not finish. Once a
stopped command has exited, whatever is left of its job is killed with it;
a process that moved itself out of the job survives, as it would a direct
call. They are recorded before the turn
itself is. A command counts
as finished only once it has confirmed that everything it started is over.
One that hasn't within about a minute and a half is torn down; then the
turn exits 3 and `hrafnar message` refuses the session until you have
checked it (see `hrafnar man message`).

A SIGINT or SIGTERM sent to a nested `hrafnar` is passed on to its
command, which handles it as a direct call does: the first ends its turns
and records them, a second forces the exit. The nested `hrafnar` waits for
the command's status and exits with it. After a second signal it waits
only as long as a forced exit can take, and a third ends it at once; either
way it exits with the status of the first signal. Killed with SIGKILL, it
cannot pass anything on, and its command is ended as when the session's
turn ends.

A session can't message or interrupt its own turn, or the turn of a session
that started it: that turn can't end before the command does. Such a
command is refused.

Calls nest at most four levels deep, with at most eight running at once
under one top-level `hrafnar`, so agents starting agents can't run away. A
call past either limit fails at once with the reason.

## Long runs

A run can take hours. A `hrafnar` call is a shell command like any other, so
the harness you call it from may stop it at a time limit, and inside a
session `hrafnar` launched that limit can be short:
`hrafnar man limits` gives each harness's. A stopped call signals
`hrafnar`, which ends the turn and records the session so you can continue
it. `hrafnar man message` covers what a signal does and how to steer a
running agent without stopping `hrafnar`.
