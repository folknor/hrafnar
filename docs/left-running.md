# Processes left running

This page covers what `hrafnar` does with the processes a run's agent
started, and what exit 3 and its report mean. Every other reason a run
failed is in `hrafnar man failures`.

## Teardown at the end of a run

When a run ends, however it ended, `hrafnar` ends whatever the run's agent
started that is still running: background commands, daemons, and shells in
sessions of their own. That includes daemons the next run starts again when
it needs them, such as a build cache server. `hrafnar` records this in the
session record (`leftovers`) and doesn't print it.

## What could not be ended

What `hrafnar` could not end is printed above the `runtime:` line, and the
command exits `3`. The lines are:

- **`left running: N processes ... started survived teardown`**, then one
  line per process with its pid and command line. `at least N` means more
  may remain that could not be identified.
- **`teardown outcome unknown: ... (keeper pid N): reason`**: `hrafnar`
  could not confirm the teardown, so processes the run started may still be
  running. Any it knew to have survived are listed under it.

Either way, the run's processes may still be changing the tree. Check them
before you start more work there. `hrafnar message` refuses the session
until you have (`hrafnar man message`).

When `hrafnar` is signalled, it prints the same report to stderr before it
exits. When `hrafnar` is killed outright, what its run started is still torn
down, but nothing is printed. The outcome is appended, best effort, to
`teardowns.jsonl` (or `teardowns-private.jsonl`) beside the session logs.
