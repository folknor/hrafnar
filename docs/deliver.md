# Delivering only to a run in flight

This page covers the two ways to send a message that only a run already in
flight may take, so `hrafnar message` never continues a session itself:
`--no-continue`, addressed to a session, and `--launch`, addressed to a
launch. `hrafnar man message` covers messages in general.

## Only to the run in flight

`--no-continue` hands the message to the run in flight and never continues
the session from `hrafnar message` itself. Use it when a turn running in your
own environment would be the wrong place for the message, such as a session
another job owns. Where the message would otherwise continue the session, it
prints `not delivered:` with the reason and exits 4, or 5 when the turn it
acted on was interrupted. These exit 4 before anything is interrupted:

- a grok turn in flight
- a run started by a `hrafnar` build that can't confirm taking a message
- a run whose `hrafnar` is stopping
- a run whose `hrafnar` has already taken as many messages as one takes

A stop that lands after the message was handed to the run may still cost
its turn, exiting 5, as can anything only the end of the turn shows, such as
something the turn started surviving teardown, or the session's prompt cache
having gone cold. A provider refusal also declines the message. If the
refusal was recorded only in the audit log, the reason is reported as a
delivery refusal even though there is no new session row. The message
isn't kept anywhere; resend it from your
own copy.

Since it starts no turn, `--no-continue` skips the checks for one: the
harness binary, a claude session's credential and a codex session's home.
The project checks of `hrafnar man message` still apply. It can't be
combined with `--cold`. Exit 4 or 5 says nothing about whether the session
can be continued later.

## To a launch

`--launch LAUNCH` addresses the message to a launch instead of a session:
the id you gave a run with `--launch-id`, or the one it printed as
`launch: ID`. Use it when what you know is which `hrafnar` you started, not
which session it is on, or when the session may have moved on to another
launch:

```sh
echo "New mail in your lane." | hrafnar message --launch job-17
```

Only a run of that launch takes the message, on whatever session it runs
now, interrupting its turn as any message does; `hrafnar message` never
continues a session itself. A run being recorded is waited for, and the turn
its launch starts next gets the message. It ends one of three ways:

- **0**, `delivered:`: the launch's run took the message.
- **4** or **5**, `not delivered:`: the launch has ended, or its run can't
  take the message, for the same reasons as under `--no-continue`. Give up
  on this message. A launch that ended, is stopping or has taken as many
  messages as one takes can't take any later one either.
- **6**, `not yet:`: no run of the launch is in flight now: it hasn't
  started its first turn, a fresh codex run hasn't reported its session yet,
  it is between turns, or it is finishing. An id with no launch recorded yet
  answers the same, because `hrafnar` can't tell it from a launch about to
  start. Retry, within a deadline of your own.

Exit 1 is a refusal before anything was sent, such as a failed project
check, a launch on another host, a launch or run whose state can't be
read, or a run this command itself runs under (an agent messaging its own
launch or one above it); or a message whose fate can't be told, as for any
message. Don't treat it as not delivered.

`--launch` can't be combined with a session ID or `--cold`. With
`--dry-run` it sends nothing and answers as the real message would before
sending: exit 1, `not delivered:` (exit 4) or `not yet:` (exit 6) for the
reasons above, or else which session the launch's run is on, and exit 0.
