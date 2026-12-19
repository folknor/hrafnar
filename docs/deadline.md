# A deadline for a run or a message

This page covers `--deadline-secs`, which makes a `hrafnar` run or message
stop by itself: what counts against the deadline, what happens when it
passes, and how to read the exit status.

```sh
echo "audit src/auth" | hrafnar -p review --deadline-secs 1800
```

Use it when you must have an end: a job runner with a limit of its own, or a
nested call that has to report back before the harness running it kills the
command (`hrafnar man limits`). Without it, a run takes as long as it takes.

## What it covers

The deadline is that many seconds, 1 or more, after `hrafnar` started. All of
the command counts against it: reading stdin, the version check, the wait for
the host launch lock, every turn it runs, an auto-resume included, and for a
message the wait for the turn in flight. Time the host spends suspended
doesn't count.

It belongs to the one command you give it to:

- A message that the run in flight took has been delivered, and exits 0. The
  run goes on, under its own deadline if it has one.
- A `hrafnar` command that the session runs doesn't inherit it. It ends with
  the turn that ran it, as always (`hrafnar man nested`).
- Given on a command run from inside a session, it goes along to the `hrafnar`
  that runs the command, and still counts from your call.

Only a run or a message takes it. A dry run, like any command that launches
nothing, refuses it.

## When it passes

`hrafnar` stops as on a first SIGTERM (`hrafnar man signals`): a wait ends at
once, a codex, claude, maki or agy turn is interrupted and recorded, so you
can continue its session, and what the command started is torn down. Grok has
no way to end a turn early, so its process is ended. The digest says
`terminated by hrafnar: hrafnar's deadline of 1800s passed`.

The deadline is when stopping begins. It normally takes seconds. `hrafnar`
allows it 5 minutes, because nested commands end their own turns first, and
then exits whatever is left, with 3. So a caller with a watchdog of its own
should set it later than the deadline plus 5 minutes.

A signal means the same after the deadline as before it: the first one lets
the turns be recorded, and the command then exits with the signal's status.

## Exit status

- **7**: the deadline passed first, and everything the command started is
  confirmed over. Nothing of it can still change the tree.
- **3**: something it started was left running, or could not be confirmed
  over, whatever the result. The output names what is known.
- **0**: the answer came first, even if the deadline passed while `hrafnar`
  was finishing up.

A run that already ended when the deadline passed keeps its status,
including a provider refusal after a watchdog reap, if there is no
recovery to stop. A deadline that prevents an automatic recovery gives 7
once everything is confirmed over. A message whose fate can't be told
exits 1. `end.exit_code` of the launch gives the command's status
(`hrafnar man launches`).

7 doesn't say how far the command got. A run that ended during its turn prints
its session ID and the command to continue it; one that ended before its turn
prints only an error, which says so. A message that was not sent says that,
and whether it had interrupted a turn.
