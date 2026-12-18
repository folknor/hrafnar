#!/usr/bin/env python3
"""Count, over every rollout under a codex home, the record shapes hrafnar has
workarounds for. Prints counts only, never transcript text.

    python3 notes/codex-rollout-survey.py [CODEX_HOME]

- stream_error records, at any level
- phase-tagged final answers as `agent_message` events, and how many have no
  assistant `message` response item with the same phase and text in the file
- turns that open and abort with no content (the exec teardown phantom), by
  the codex version that created the session, and how many end their file
- thread ids with more than one rollout, `THREAD_ROLLOUT` names (a reverted
  thread) and compressed rollouts
- exec sessions whose turns ran in more than one working directory
"""

import collections
import json
import pathlib
import sys

home = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else "~/.codex").expanduser()
Counter = collections.Counter

files = bad_lines = 0
stream_errors = Counter()
events, events_alone = Counter(), Counter()
items = Counter()
phantoms, phantoms_last = Counter(), Counter()
turns, history_modes = Counter(), Counter()
moved = Counter()
threads = collections.defaultdict(list)
named = Counter()

for path in sorted((home / "sessions").rglob("*")):
    if path.name.endswith(".jsonl.zst"):
        named["compressed"] += 1
        continue
    if not path.name.endswith(".jsonl"):
        continue
    files += 1
    if "_" in path.name:
        named["reverted"] += 1
    version = origin = "?"
    event_answers, item_answers = [], set()
    in_turn = content = last_phantom = False
    had_turn = False
    cwds = set()
    for line in path.open("rb"):
        try:
            rec = json.loads(line)
        except ValueError:
            bad_lines += 1
            continue
        payload = rec.get("payload")
        if not isinstance(payload, dict):
            continue
        top, kind = rec.get("type"), payload.get("type")
        if top == "session_meta" and version == "?":
            version = ".".join(str(payload.get("cli_version")).split(".")[:2])
            origin = payload.get("originator")
            threads[payload.get("id")].append(path)
            history_modes[(version, payload.get("history_mode"))] += 1
            continue
        if top == "turn_context":
            cwds.add(payload.get("cwd"))
            continue
        if kind == "stream_error" or top == "stream_error":
            stream_errors[version] += 1
        if kind in ("task_started", "turn_started"):
            had_turn = had_turn or in_turn
            in_turn, content, last_phantom = True, False, False
            turns[version] += 1
        elif kind == "turn_aborted":
            if not content and had_turn:
                phantoms[version] += 1
                last_phantom = True
        elif (
            kind in ("user_message", "reasoning", "task_complete", "item_completed")
            or (kind == "message" and payload.get("role") != "developer")
            or (kind == "agent_message" and top == "event_msg")
            or str(kind).endswith(("_call", "_call_output"))
            or top == "token_usage_record"
        ):
            content, last_phantom = True, False
        if payload.get("phase") == "final_answer":
            if kind == "agent_message":
                events[version] += 1
                event_answers.append(payload.get("message"))
            elif kind == "message" and payload.get("role") == "assistant":
                items[version] += 1
                item_answers.add(
                    "".join(
                        c.get("text", "")
                        for c in payload.get("content") or []
                        if c.get("type") == "output_text"
                    )
                )
    events_alone[version] += sum(a not in item_answers for a in event_answers)
    if last_phantom:
        phantoms_last[version] += 1
    if origin == "codex_exec" and len(cwds) > 1:
        moved[version] += 1


def show(title, counter):
    print(f"{title}: {sum(counter.values())}")
    for key, n in sorted(counter.items(), key=lambda kv: str(kv[0])):
        if n:
            print(f"    {key}: {n}")


print(f"rollouts: {files}, lines that are not JSON: {bad_lines}")
show("turns by creating version", turns)
show("stream_error", stream_errors)
show("final answers as agent_message events", events)
show("  of those with no matching assistant message", events_alone)
show("final answers as assistant messages", items)
show("phantom turns", phantoms)
show("  files ending in one", phantoms_last)
show("history modes", history_modes)
show("names", named)
print("threads with more than one rollout:", sum(len(p) > 1 for p in threads.values()))
show("exec sessions with more than one cwd", moved)
