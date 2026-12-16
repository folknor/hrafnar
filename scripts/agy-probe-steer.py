#!/usr/bin/env python3
"""Probe what agy does with a stream-json message sent while a turn runs.

Starts `agy --input-format stream-json --output-format stream-json -p=`,
sends a long first message, waits until the first turn is streaming text,
sends a second message, then closes stdin and prints a condensed event log:
each step and result with its time since start, text deltas joined per step.
Whether the second message's `user_input` step lands before or after the
first turn's `result` shows whether agy queues it, injects it mid-turn, or
interrupts the first turn.

usage: scripts/agy-probe-steer.py [delay-secs] [agy args...]
Costs real model turns on the signed-in account.
"""

import json
import queue
import subprocess
import sys
import threading
import time

FIRST = "Write the numbers from 1 to 2000, one per line, with no other text."
SECOND = "Stop counting now. Reply with only the word: STEERED"
STREAM_WAIT_SECS = 90
EXIT_WAIT_SECS = 300


def user(text):
    message = {"event": "user", "message": {"role": "user", "content": text}}
    return json.dumps(message) + "\n"


def main():
    delay = float(sys.argv[1]) if len(sys.argv) > 1 else 2.0
    extra = sys.argv[2:]
    child = subprocess.Popen(
        ["agy", "--input-format", "stream-json", "--output-format", "stream-json",
         *extra, "-p="],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        restore_signals=True,
    )
    lines = queue.Queue()

    def pump():
        for line in child.stdout:
            lines.put((time.monotonic(), line.rstrip("\n")))
        lines.put(None)

    threading.Thread(target=pump, daemon=True).start()
    start = time.monotonic()
    child.stdin.write(user(FIRST))
    child.stdin.flush()

    events = []
    deadline = start + STREAM_WAIT_SECS
    streaming = False
    while not streaming:
        try:
            item = lines.get(timeout=max(0.0, deadline - time.monotonic()))
        except queue.Empty:
            break
        if item is None:
            break
        events.append(item)
        streaming = '"text_delta"' in item[1]
    if not streaming:
        print(f"first turn did not stream within {STREAM_WAIT_SECS}s")
    else:
        time.sleep(delay)
        sent = time.monotonic()
        child.stdin.write(user(SECOND))
        child.stdin.flush()
        events.append((sent, "<<< second message sent"))
    child.stdin.close()

    deadline = time.monotonic() + EXIT_WAIT_SECS
    while True:
        try:
            item = lines.get(timeout=max(0.0, deadline - time.monotonic()))
        except queue.Empty:
            print(f"still running {EXIT_WAIT_SECS}s after stdin closed, killed")
            child.kill()
            break
        if item is None:
            break
        events.append(item)
    child.wait()

    print(f"exit: {child.returncode}")
    pending = None
    for at, line in events:
        stamp = f"{at - start:7.2f}s"
        try:
            event = json.loads(line)
        except ValueError:
            print(stamp, line)
            continue
        kind = event.get("event")
        body = event.get(kind) if isinstance(event.get(kind), dict) else {}
        if kind == "step_update" and body.get("state") == "ACTIVE" and "text_delta" in body:
            key = body.get("step_index")
            if pending and pending[0] == key:
                pending[2].append(body["text_delta"])
            else:
                if pending:
                    print(pending[1], f"step {pending[0]} text:", repr("".join(pending[2])[-80:]))
                pending = (key, stamp, [body["text_delta"]])
            continue
        if pending:
            print(pending[1], f"step {pending[0]} text:", repr("".join(pending[2])[-80:]))
            pending = None
        if kind == "init":
            print(stamp, "init", body.get("permission_mode"))
        elif kind == "step_update":
            print(stamp, "step", body.get("step_index"), body.get("step_type"), body.get("state"),
                  body.get("tool_name", ""))
        elif kind == "result":
            text = body.get("response", "")
            print(stamp, "result", body.get("status"), body.get("finished_reason", ""),
                  "turns", body.get("num_turns"), "tail", repr(text[-60:]))
        else:
            print(stamp, json.dumps(event)[:300])
    if pending:
        print(pending[1], f"step {pending[0]} text:", repr("".join(pending[2])[-80:]))
    print("--- stderr")
    print(child.stderr.read(), end="")


main()
