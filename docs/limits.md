# Command time limits

This page says how long one shell command may run inside a session
`hrafnar` launched, per harness, and what that means for a `hrafnar` call,
which is a shell command like any other.

## In your own session

Start `hrafnar` with the largest timeout your harness allows. A run can take
hours, and when your harness stops the call at its limit, it signals
`hrafnar`, which ends the turn and records the session so you can continue
it (`hrafnar man message`). To have `hrafnar` stop by itself before that, and
say that it did, give it a deadline (`hrafnar man deadline`).

## Inside a session hrafnar launched

The limits on one command, a nested `hrafnar` call included, are:

- **Claude: 20 minutes, then the command is killed.** Every shell command
  runs in the foreground. Background commands are off: a model can end its
  turn while one runs, and an interrupt then would pass its interim reply
  off as the run's answer. An agent can't
  ask for longer: under a `dontAsk` allowlist that names commands, a call
  carrying its own `timeout` is refused, and the maximum is the same 20
  minutes anyway.
- **Grok: conditional time limits.** A command holds the foreground for
  the timeout the model gave it (2 minutes by default), capped by the
  applicable foreground budget. When that wait expires, grok backgrounds
  the command if it can and kills it otherwise. `hrafnar` defaults both
  budgets to 20 minutes. A profile's `env` can override
  `GROK_FOREGROUND_BLOCK_BUDGET_MS` for backgroundable commands or
  `GROK_MAX_FOREGROUND_BLOCK_MS` for commands that must stay in the
  foreground. When the model's turn ends, grok waits up to 20 minutes for
  pending background work and kills what is still running.
  `hrafnar man failures` explains when the model is woken to read results.
- **Agy: no hard limit.** `hrafnar` sets none, and agy kills none. A
  command still running after the wait the model gave it, at most 10
  seconds, moves to the background and keeps running. The headless run
  waits for it, even past the model's answer, and wakes the model with its
  output when it ends.
- **Codex and maki: their own limits.** `hrafnar` sets none.

## Raising claude's limit

A claude profile entry can raise the limit for a fresh run by setting
`BASH_DEFAULT_TIMEOUT_MS` and `BASH_MAX_TIMEOUT_MS` in its `env`, in
milliseconds (`hrafnar man profiles`). A `hrafnar message` to the session
carries no profile env, so the turn it starts is back at 20 minutes,
whatever the sender's environment says.
