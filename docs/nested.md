# Running hrafnar from inside a session

This page covers a `hrafnar` command an agent runs inside a session that
`hrafnar` launched: how it is relayed, what environment it gets, how it ends
with the turn, and the limits on nesting. Which run started which, and how
to read the tree, is in `hrafnar man tree`.

## How a nested command runs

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
started this way is recorded like any other.

agy's shell, under `workspace-write`'s sandbox too, receives what a nested
`hrafnar` needs: `HRAFNAR_BROKER`, the launching `hrafnar`'s socket, when
that `hrafnar` has one; `HRAFNAR_WORKER_RUN`; and `HRAFNAR_CONFIG_FILE`
when the config is pinned. An agy entry without `sandbox` runs on agy's own
settings, which can hide that socket from agy's shell; the nested call then
fails `cannot reach the hrafnar that launched this session`
(`hrafnar man sandbox`).

A run whose socket can't start warns and runs on; a nested call in it runs
inside the sandbox with no parent recorded. A profile with
`nested = "required"` fails such a run instead, with exit 1, before the
harness starts, and so does a message that could continue its session,
which delivers nothing. Its launch records why (`hrafnar man launches`).

## Its environment and process settings

It gets the environment of the `hrafnar` that launched the session, not that
of the tool call that ran it. A variable set where the outermost `hrafnar`
started therefore reaches every `hrafnar` in the tree, and their harnesses
as `hrafnar man run` says under "The harness's environment". One that only
a tool call set, or only a profile's `env` gave a session, does not reach
the nested command. Pass it in the instructions or set it in the nested
run's own profile instead.

The command runs as a job of its own, outside the call's process group,
with the process settings of the `hrafnar` that launched the session
rather than the call's: its resource limits and umask. On a terminal with
`stty tostop` set, writing to it can stop the command where a direct call
in the foreground would not; harness tool calls have no terminal.

## Telling a worker from your own session

Every harness process `hrafnar` starts, for a fresh run, a message or a
resume, has `HRAFNAR_WORKER_RUN` set to its run ID, never empty, and a
profile's `env` can't change it. The harness's hooks inherit it. Use it in a
hook or a script of yours that should act only in sessions you started
yourself: do nothing when it is set and not empty.

## When the turn ends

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
command, which handles it as a direct call does (`hrafnar man signals`):
the first ends its turns and records them, a second forces the exit. The
nested `hrafnar` waits for the command's status and exits with it. After a
second signal it waits only as long as a forced exit can take, and a third
ends it at once; either way it exits with the status of the first signal.
Killed with SIGKILL, it cannot pass anything on, and its command is ended
as when the session's turn ends.

## Finishing your own launch

Run `hrafnar finish` in a tool call of a Claude Code session started by
hrafnar with nested calls available. If hrafnar could not install the finish
hook, the command exits 1 and leaves the launch open to messages.
A successful command closes the launch
to messages and lets the current tool batch complete. The launch exits 0
after Claude stops and hrafnar records the turn and confirms teardown.
Unconfirmed teardown exits 3. An operator abort still takes precedence.

If a message already committed its interrupt, finish fails and the launch
can continue with that message. A finish applies only to the invocation
that made the call. `message --launch` and `message --no-continue` report
non-delivery when finish wins.

## Limits

A session can't message or interrupt its own turn, or the turn of a session
that started it: that turn can't end before the command does. Such a
command is refused.

Calls nest at most four levels deep, with at most eight running at once
under one top-level `hrafnar`, so agents starting agents can't run away. A
call past either limit fails at once with the reason.
