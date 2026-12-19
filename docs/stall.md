# A stalled codex run

This page covers the codex stall watchdog: what counts as progress, what a
stalled run's digest says, and what happens next. Every other reason a run
failed is in `hrafnar man failures`.

## What a stall is

A stall is a codex run that makes no progress, with no final answer, for
`stall_timeout_secs` (set in `[_defaults]`; `0` turns the check off).
`hrafnar` stops it as stalled. Progress is codex writing something new to its
transcript, or reporting on its output that a turn or item started, changed
or ended. Codex normally does one or the other every few minutes, even while
it waits on a long command, so `hrafnar` treats a long gap as a run getting
nowhere. That rule is empirical: a change in how often codex reports could
make it misfire, and a command that outlasts the timeout without codex
checking on it is stopped too.

Codex retrying a request isn't progress. When the model is at capacity, a
rate limit is hit or the connection drops, codex retries for as long as the
server keeps saying to wait, so a run stuck retrying is stopped like any
other stall. The check doesn't need the transcript: a run whose transcript
can't be found or read is bounded by its output alone.

## Reading a stalled run

A stalled run's digest says `terminated by hrafnar`, with how long the run
went without progress and the transcript's last event. When codex had
printed a retry notice, `last retry notice:` gives the latest one and how long
before the end it arrived. The run may then have been waiting on the model, so
for a model at capacity try another harness of the profile (`--harness`), or
message the session later. Codex can recover
after a notice, so it is evidence, not the cause.

After a stall the output ends with the command to continue the session, and
the suggestion to rerun on another of the profile's harnesses when the model
was at capacity.

## After a stall

`hrafnar` files an incident bundle and treats the stall as a death, so it
resumes the session once, as `hrafnar man failures` says under "A death". A
run stuck retrying is therefore stopped twice, each attempt after the
timeout without progress, before its caller hears back; the reported result
then says the resume also ended without an answer.
