# Cold sessions

This page covers the continuation limit: when `hrafnar message` refuses to
continue a session because its prompt cache has likely expired, and how
`--cold` lifts that refusal.

## The continuation limit

A message pays off only while the harness's prompt cache is warm, so `hrafnar`
refuses a session idle too long:

| Harness | Refused when last touched more than |
|---|---|
| codex | 27 minutes ago |
| claude | 55 minutes ago |
| grok | 55 minutes ago |
| maki | 55 minutes ago |
| agy | 4 minutes ago |

These are continuation limits, sized to each harness's default cache
lifetime, not a promise that the cache is warm before them. agy's cache is
best effort: a session continued within its limit can still miss it. A
claude session on a 5-minute `prompt_cache_ttl` is held to the same limit:
past five minutes its prefix may be written to the cache again, at the
5-minute rate, and the message says so.

"Last touched" is the last time a turn showed the model answering: a
response, or a tool call the model made. That moment wrote the cache,
whether or not the turn went on to produce an answer. A turn that ended
before the model answered anything, a resume that died at startup say,
leaves the clock where it was, so it cannot make a cold session look warm.
`hrafnar sessions ID` shows the clock as `last model evidence`.

A session in which no turn ever showed the model answering is aged from when
it was opened, and the message warns that the cache warmth is unknown and the
session prefix may be reprocessed. That gives a first turn that died early
one window to be continued, never more. A record from before `hrafnar`
recorded this evidence counts from when its turn ended, and one with no usable
timestamp is never refused as cold.

A run in flight that a message interrupts continues the session with it only
within the limit, counting the turn it interrupted. Past it, the run leaves
the message to `hrafnar message`, which applies the limit as above: it
refuses, though the turn was already interrupted, or under `--cold`
continues the session itself.

When `hrafnar` refuses a cold session, start a fresh run. Restate in its
instructions what the new session needs to know: the question, what has been
established, and what is left.

## Continuing anyway

When reprocessing the session's history is still the cheaper option, as for a
long run cut short by a usage limit, an outage or a reboot, pass `--cold`. It
lifts the refusal for a session past its limit, and for one whose window
cannot be established, and no other refusal. Before sending, the message says
how long ago the session was last touched (or opened, or that its age is
unknown) and that its history is likely reprocessed at the uncached rate, or
on a 5-minute claude cache written to it again. `--cold` on a session within
its limit changes nothing.
