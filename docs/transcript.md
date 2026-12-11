# Transcripts

This page covers `hrafnar transcript`, which prints a session's transcript as
decoded entries: what each side said, every tool call and its result, and the
run each entry belongs to. Where `hrafnar` keeps its own records is in
`hrafnar man sessions`; runs and their ids are in `hrafnar man tree`.

## Which sessions

`hrafnar transcript ID` reads the transcript the harness wrote for the
session:

- a claude or codex session `hrafnar` recorded, from wherever its rows say
  the harness kept it
- a claude session `hrafnar` did not start, looked up under the claude config
  directory of the current environment (`CLAUDE_CONFIG_DIR`, else
  `~/.claude`)

A grok or maki session is refused: `hrafnar` does not read their transcripts.
A transcript that is missing or unreadable, or a claude transcript found in
more than one place, is an error that says which. For a codex session the
first file that identifies itself as the session is read. `-C` asserts the
recorded session's project, as for `hrafnar sessions ID`.

## Entries

Entries are numbered from 0 in the order the harness wrote them. Each has a
`kind`:

- **`user`**: what the operator sent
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
subagent's `agent_id`. Claude subagents that write a file of their own are not
read.

A `user` entry is the operator's prompt as the harness confirmed it; how a
message is told apart from injected text is the harness's own record, never
the look of the text. While a turn is still being written, an `unconfirmed`
entry can become `user` or `context` on a later read; its number does not
change.

## Runs

Each entry carries the `run_id` of the invocation that appended it, when
`hrafnar` can show that: `hrafnar` records the part of the file each claude
and codex invocation appended, checked against the file when the invocation
ends and again on every read. An entry's `run_id` is null when:

- the invocation was recorded before this was
- the part could not be established, for example because the harness rewrote
  the file during the run
- the file was rewritten since, so the part no longer matches
- something other than a `hrafnar` run wrote it, such as the harness used
  directly
- more than one run's recorded part holds it
- the run that wrote it has not been recorded yet: a turn in flight. Its
  entries gain their `run_id` on a read after it ends, a later page of the
  same `--expect` read included, since `--expect` holds the file's bytes and
  not which runs have been recorded

A `run_id` says the entry was written while that invocation ran, not that the
invocation authored it: a harness that copies earlier messages forward when
it compacts a conversation copies them into the run in progress.

## Coverage

The output says what the view could not include, so a short result is never
mistaken for a complete one:

- record shapes the decoder does not recognise, with counts
- lines that are not JSON
- each recorded run's part of the file, and whether it still verifies
- how many entries no verified part holds

## Paging

`--from N` starts at entry `N` and `--limit N` caps the page. A read covers
the file up to the end of its last complete record. Each page prints a
`continuation`; pass it with `--expect` to read the next page from exactly the
same bytes, so the numbering and every entry's kind stay as the earlier pages
saw them. When those bytes changed, the read is refused, and the transcript
must be read again from the start. Without `--expect`, each call reads the
file as it is now.

## Output

The text form prints one line per entry, long text cut, then the coverage and
the continuation. `--json` prints one object: `session`, `harness`, `path`,
`bytes` (how much of the file the read covers), `continuation`, `total` (the
entries in the whole view), `from`, `entries`, and `coverage` with `skipped`,
`malformed`, `spans` (each with `run_id`, `start`, `end` and `verified`) and
`unattributed`.
