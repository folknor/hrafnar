# Transcripts

This page covers `hrafnar transcript`, which prints a session's transcript as
decoded entries: what each side said, every tool call and its result, and the
run each entry belongs to. Where `hrafnar` keeps its own records is in
`hrafnar man sessions`; runs and their ids are in `hrafnar man tree`.

## Which sessions

`hrafnar transcript ID` reads the transcript the harness wrote for the
session:

- a claude, codex or agy session `hrafnar` recorded, from wherever its rows
  say the harness kept it
- a claude, codex or agy session with no record yet because its first run on
  this host has not been recorded, from where that run keeps it; its
  entries are attributed as "Runs" describes, so none until a record is
  written
- a claude session `hrafnar` did not start, looked up under the claude config
  directory of the current environment (`CLAUDE_CONFIG_DIR`, else
  `~/.claude`). A session whose row can't be read is not one of these: it is
  refused, naming the row (`hrafnar man session-log`)

A grok or maki session is refused: `hrafnar` does not read their transcripts.
A transcript that is missing or unreadable, or found in more than one place,
or in one while another could not be searched, is an error that says which.
A codex session is in more than one place when its transcript was copied or
restored beside the original, and when the session was reverted to an earlier
turn in codex, which goes on in a new file and leaves the old one. One you
archived in codex, or whose transcript codex compressed (`.jsonl.zst`), reads
as before, its entries still attributed to their runs. For a
session with no record yet, a transcript not found says where it was looked
for. A fresh codex or agy run cannot be found until the harness has named
its session to `hrafnar`, which `hrafnar sessions` then lists it under. An
agy session is looked up under `.gemini/antigravity-cli` in the `HOME` its
runs had, or the current environment's for a row that recorded none. `-C`
asserts the session's project: the recorded one, or for a session with no
record yet the project its run was launched in.

## Subagents

Claude writes each subagent's transcript to a file of its own beside the
session's. Each is a separate stream: `hrafnar transcript ID` reads the main
one, and `hrafnar transcript ID --agent AGENT` reads subagent `AGENT`'s, with
the same entries, paging and coverage. An agent id is letters, digits, `_`
and `-`. `--agent` and `--agents` refuse a codex or agy session.

In a subagent's stream every entry's `run_id` is null: what each run
appended is recorded for the main file only.

`--agent` and `--agents` find the session by either its main transcript or
its subagent directory, so they still work once the main file is gone,
under every claude config directory the session used. A session found in
two places, or in one while another could not be searched, is refused
rather than guessed. With the main file gone, `--agents` reports it in
`errors` and is not `complete`, so a parent only the main stream could show
is `unknown`. A subagent page's continuation still reads as long as the
session is found at the same place and the subagent's bytes it covered are
unchanged.

`hrafnar transcript ID --agents` lists the subagent streams as they are now.
For each: `agent_id`, `path`, `description` and `agent_type`, the
`spawn_call_id` of the tool call claude records as having started it, and
`meta`, which says whether that record (claude's sidecar file) was `ok`,
`missing`, `unreadable` or `malformed`. A sidecar is malformed when its
description, agent type or call id is present but not a non-empty string;
one it lacks is null under `ok`, and every field is null otherwise. Two more
come from the sidecar when it states them: `model`, the model it records
the subagent running on, and `finished`, true or false as it records it.
Each is null when the sidecar does not state it usably; a null `finished` is
unknown, not unfinished. A subagent whose own file could not be read carries
an `error`.

`parent` says which stream holds a decoded tool call with that
`spawn_call_id`, among the streams read:

- **`main`**: the main stream
- **`agent`**: one other subagent's stream, named in `parent_agent_id`
- **`self`**: only the subagent's own stream, so it is not where it started
- **`ambiguous`**: more than one stream
- **`not_found`**: no stream, and every stream was read
- **`unknown`**: no stream read, but not every stream was read
- **`no_call_id`**: there is no call to look for

`complete` is true when the subagent files were listed in full and every
stream, the main one included, was read through its last complete record;
`errors` says what kept it false, beyond a subagent's own `error`. Records
the decoder could not read do not make it false: a call in one is not seen,
as in a page's coverage. A parent is what that read saw: a call or a
subagent written after it shows on a later listing. The listing is not
paged and takes no `--expect`.

## Entries

Entries are numbered from 0 in the order the harness wrote them. Each has a
`kind`:

- **`user`**: the stream's input: what the operator sent, or in a
  subagent's stream, what its parent agent sent
- **`context`**: instructions the harness injected, such as its system
  prompt, the project's agent instructions, or a compaction summary
- **`unconfirmed`**: a user-role message whose source the transcript does not
  settle, user or injected
- **`assistant`**: the model's text; a codex message carries its `phase`,
  `commentary` or `final_answer`
- **`reasoning`**: the model's reasoning, as far as the harness kept it
- **`tool_call`**: a tool call, its `name`, `call_id` and full `arguments`
- **`tool_result`**: a tool's result, its `call_id` and `content`

Text, arguments and results are as the harness recorded them; a harness that
cut a long tool result before writing it leaves it cut. An entry also has
the byte `offset` and `end` of the record it came from, its `timestamp` when
recorded, and for claude whether it is from a subagent (`sidechain`) and that
subagent's `agent_id`.

An agy entry can also have:

- **`status`**: how its step ended, such as `ERROR` or `CANCELED`, when it did
  not end normally. A response cut off with no text, reasoning or tool call
  is an `assistant` entry with a `status` and no text
- **`error`**: the error the step recorded
- **`exit_code`** and **`media`**: the exit code of a tool result, and where
  agy keeps the images it returned

agy records no call ids. `hrafnar` infers an agy `call_id` from position: a
response's calls are matched in order to the results that directly follow it.
Both ends then carry `call_id_inferred: true`, and the match can be wrong. A
batch with a step missing, or more or fewer results than calls, gets no
`call_id`, and while a turn is still being written a later read can add or
withdraw one. A `call_id` without `call_id_inferred` is the harness's own.

An agy `user` entry is the whole message agy recorded, with the tags and the
metadata agy adds around the text. It can also be a message `hrafnar` itself
sent, to continue a turn a permission denial cut short.

A `user` entry is that input as the harness confirmed it; how a
message is told apart from injected text is the harness's own record, never
the look of the text. While a turn is still being written, an `unconfirmed`
entry can become `user` or `context` on a later read; its number does not
change.

## Runs

Each entry carries the `run_id` of the invocation that appended it, when
`hrafnar` can show that: `hrafnar` records the part of the file each claude,
codex and agy invocation appended, checked against the file when the
invocation ends and again on every read. An entry's `run_id` is null when:

- the invocation was recorded before this was
- the part could not be established, for example because the harness rewrote
  the file during the run
- the file was rewritten since, so the part no longer matches
- it was written while no `hrafnar` run of the session was going, such as by
  the harness used directly
- more than one run's recorded part holds it
- the row of the run that wrote it can't be read
- the run that wrote it has not been recorded yet: a turn in flight. Its
  entries gain their `run_id` on a read after it ends, a later page of the
  same `--expect` read included, since `--expect` holds the file's bytes and
  not which runs have been recorded

A `run_id` says the entry was written while that invocation ran, not that the
invocation authored it: a harness that copies earlier messages forward when
it compacts a conversation copies them into the run in progress, and what a
harness used directly on the same session adds during a run counts as the
run's.

## Coverage

The output says what the view could not include, so a short result is never
mistaken for a complete one:

- record shapes the decoder does not recognise, with counts
- lines that are not JSON
- each recorded run's part of the file, and whether it still verifies
- how many entries no verified part holds
- rows of the session, or log files, that could not be read

## Paging

`--from N` starts at entry `N` and `--limit N` caps the page. A read covers
the stream's file up to the end of its last complete record. Each page prints
a `continuation`; pass it with `--expect` to read the next page of the same
stream from exactly the same bytes, so the numbering and every entry's kind
stay as the earlier pages saw them. When those bytes changed, or the token
came from another session or stream, the read is refused, and the stream
must be read again from the start. Without `--expect`, each call reads the
file as it is now.

## Following a session

`hrafnar transcript ID --json --watch` prints the transcript as it is now, as
one JSON object on one line, then another line for each change. It takes
`--agent` too. Every line has the fields "Output" describes, but its
`entries` are only those that are new or changed since the line before. To
keep a copy up to date:

1. Put each entry at its number `n`, replacing the one there.
2. Drop every entry numbered `total` or above.

An earlier entry comes again when it changes, such as an `unconfirmed` one
that turned out to be `user`. It does not come again only because its run was
recorded and it gained a `run_id`: you get a line whose `coverage.spans`
holds the run, and an entry between a verified span's `start` and `end` is
that run's. `from` is the number of the first entry on the line.

An entry is printed when the harness has written it to its transcript, so
text arrives a message at a time, not a word at a time. The end of a turn is
not marked: `hrafnar ps --json --watch` says what is running
(`hrafnar man ps`). The watch goes on between turns, and shows the next one
when the session is continued.

To pick up where you left off, pass the last line's `continuation` with
`--expect`. The first line then holds what changed since. If it is refused,
the transcript was rewritten: drop your copy and watch without `--expect`.
The continuation of an ordinary page works too, once you have read every
page up to it.

A session whose first run is in flight and has written no transcript yet is
waited for. The watch ends when you interrupt it, close the pipe, or the
transcript can no longer be read.

## Output

The text form prints one line per entry, long text cut, then the coverage and
the continuation. `--json` prints one object: `session`, `harness`, `agent`
(null for the main stream, else the subagent's `agent_id` with its listing
fields `meta`, `description`, `agent_type` and `spawn_call_id`), `path`,
`bytes` (how much of the file the read covers), `continuation`, `total` (the
entries in the whole view), `from`, `entries`, and `coverage` with `skipped`,
`malformed`, `spans` (each with `run_id`, `start`, `end` and `verified`),
`unattributed` and `unreadable`.
