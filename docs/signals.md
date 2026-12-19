# Signals to hrafnar

This page covers what a signal sent to a `hrafnar` process does, for a run,
a message or any other command. To stop an agent, don't signal `hrafnar`:
use `hrafnar message` or `hrafnar interrupt` (`hrafnar man message`).

## Never kill hrafnar to stop an agent

Interrupt a turn with `hrafnar message` or `hrafnar interrupt`, never by
stopping or killing the `hrafnar` process. A signal to the process works in
stages:

1. The first SIGINT, SIGTERM or SIGHUP (a closed terminal; ignored under
   `nohup`) ends its codex, claude, maki and agy turns
   the way `hrafnar interrupt` does, records them within a bounded wait,
   tears down what is left, and then lets the command finish and print its
   result.
2. A further signal exits without waiting. The sessions it was running stay
   refused by `hrafnar message` until you check them, as
   `hrafnar man message` says under "Which sessions can be messaged".
   A `hrafnar message` forced to exit before it reports its outcome says
   nothing about its message: the run in flight may already have taken it,
   or may still take it. Check `hrafnar sessions ID` before sending it again.

Neither stage waits for a stderr that nobody reads: what it can't take within
a moment is lost.

SIGKILL loses the record and leaves the sessions refused, though what the
runs started is still torn down. Grok turns aren't ended gracefully at any
stage. A session without a record can't be continued at all.

A signal to a `hrafnar` run inside a session is passed on to the command it
relays (`hrafnar man nested`).
