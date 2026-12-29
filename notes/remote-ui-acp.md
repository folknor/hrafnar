# ACP, `hrafnar serve` and the remote UI

Exploration from 2026-12-29. Nothing here is decided or scheduled.

## The problem

The operator's own UI (a herdr-inspired TUI, a GPUI app and a phone app)
shows harness TUIs in alacritty terminals over ssh. It works, with two
annoyances:

- **Typing lag.** Every keypress is a round trip, which is tiring on mobile.
- **Pane size.** Claude Code renders fullscreen into a pane of, say, 100x60.
  On the phone the pane must be resized to something like 60x100, or scaled
  down and panned like a canvas.

Both have one cause: the server sends a finished screen. A PTY has one size at
a time, and every edit is redrawn on the far side. The full fix is for the
device to receive the conversation as data and lay it out itself.

## Small fix: a local composer

Needs no hrafnar change. The app gets a native text box; on send it writes the
whole message to the remote terminal as a bracketed paste plus Enter. Buttons
cover Esc, Ctrl-C, arrows and y/n.

- Fixes typing, not pane size.
- Slash-command and `@file` completion suffer, since the TUI sees the text
  only on send.
- mosh is the alternative, but its predictive echo guesses at the screen, and
  these TUIs redraw their own input boxes. Not tried.

## Full fix: `hrafnar serve`

A server on each host, with the existing apps as clients. A sketch:

- **Transport:** one WebSocket per host, carrying session summaries,
  subscriptions to the open conversations, and commands. SSE plus POST was
  considered first; changing subscriptions as the user moves between sessions
  fits a socket better, and approvals or a terminal could be added later.
- **Reading:** a snapshot, then changes from a cursor, cached on the device.
  The cursor carries a log id as well as a position, so a replaced log is not
  mistaken for the old one.
- **Sending:** commands are never resent automatically on reconnect. Each send
  carries an id, so a deliberate retry cannot deliver twice.
- **State:** the files on disk stay the source of truth, so CLI runs show up
  and a server restart loses nothing. Each run is its own hrafnar process, so
  a server crash does not end it.
- **Capabilities:** clients ask what a harness can do, never its name.
- **Libraries:** `../straumr` has an HTTP server with WebSocket upgrades and a
  WebSocket client, both with Tokio support. It is on `0.0.x`, where any
  release may break the API. Judged from its README only.
- **Terminals:** alacritty over ssh stays for shells.

What exists already: `entries` decodes claude, codex and agy transcripts into
one entry model; launch, message, interrupt and the session records are
shared across harnesses. `hrafnar __serve` is not this server: it runs one
command per ssh connection for `-H`.

What is missing:

- following a transcript live; `hrafnar transcript` reads snapshots
- token-by-token text, which needs work in each adapter
- grok and maki transcripts, which `hrafnar transcript` refuses
- steering without interrupting: a message sent mid-turn interrupts the turn
  and resumes the session, and a grok turn in flight is refused
- a way to put a harness's permission prompt to a person and return the
  answer; none was seen, though the code was not searched for one

The operator uses the interactive TUIs today and hrafnar runs harnesses
headless, so moving over also loses pickers and slash commands unless they get
equivalents.

## Where ACP fits

The Agent Client Protocol carries messages, tool calls and diffs as data, and
has permission requests built in. That makes it a candidate for the link
between hrafnar and the harnesses. It mostly assumes one client per agent, so
a desktop and a phone on the same live session still need a server between.

State on 2026-12-29:

- v1 is stable. v2 is a prerelease, latest schema `2.0.0-beta.9` (2026-12-22).
  Much of its recent work is on replay, resume and background work, which
  matter for a client that keeps losing its connection.

| Harness | Route | v1 | v2 |
|---|---|---|---|
| claude | `claude-agent-acp`, on the Claude Agent SDK | yes | preview; steering is v1 only |
| codex | `codex-acp`, on `codex app-server` | yes | documented in its README |
| agy 1.6.2 | native, `agy acp` | yes | no |
| grok, maki | not checked | | |

- Both adapters come from the `agentclientprotocol` GitHub organisation, not
  from Anthropic or OpenAI. Their rows are from their READMEs; neither was
  run.
- The agy row was probed: offered `protocolVersion: 2` in `initialize`, it
  answered 1.

## T3 Code

`research/t3code` is a similar product: a Node WebSocket server wrapping
provider CLIs for web, desktop and mobile clients. The socket, the cursor with
a log id, no automatic resend and capabilities over names all come from its
`docs/internals/`.

It also accepts local ACP commands, so a `hrafnar acp` command could make
hrafnar an agent inside it. Not pursued, because the operator already has a
UI.

## If this is picked up

1. Build the composer alone if typing is what hurts. It stays useful later
   with a different backend.
2. Look at ACP again once v2 is stable, and whether agy has followed.
3. Check grok and maki for ACP support.
4. Decide first whether tool calls are approved from the UI or profile
   permissions are enough. That decides how much the adapters must change.
