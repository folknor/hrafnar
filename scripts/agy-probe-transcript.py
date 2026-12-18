#!/usr/bin/env python3
"""Probe how agy writes a conversation's transcript_full.jsonl.

Runs four processes on one conversation the way hrafnar does (one stream-json
`user` line on stdin, `-p=` last): a fresh turn with tool calls, a resume, a
resume interrupted with SIGINT mid-turn, and a resume after that. While each
runs, the transcript is polled; after each exit it is read again, at once and
a few seconds later. It reports, per process:

  - when the file first existed, relative to `init`
  - whether every read began with the bytes of the read before it, the
    condition `harness::span` needs to attribute bytes to a run
  - whether the file changed after the exit, and whether it ends in a newline
  - the records the process appended: step index, source, type, status

and, at the end, whether transcript_full.jsonl ever marked a field truncated.
Re-run after an agy upgrade to re-check `reference/agy.md`, "Transcript".

usage: scripts/agy-probe-transcript.py [agy args...]
e.g.   scripts/agy-probe-transcript.py --model gemini-4-neon-low
Costs real model turns on the signed-in account.
"""

import json
import os
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path

POLL_SECS = 0.05
SETTLE_SECS = 4
WAIT_SECS = 180
INTERRUPT_AFTER_SECS = 6
ROOT = Path("~/.gemini/antigravity-cli/brain").expanduser()
SCRATCH = Path(__file__).resolve().parent.parent / "target" / "agy-probe"


def transcript(conversation):
    return ROOT / conversation / ".system_generated" / "logs" / "transcript_full.jsonl"


def read(path):
    try:
        return path.read_bytes()
    except FileNotFoundError:
        return None


def records(data):
    out = []
    for line in data.split(b"\n"):
        if line.strip():
            try:
                out.append(json.loads(line))
            except ValueError:
                out.append({"type": "NOT JSON"})
    return out


def turn(label, prompt, cwd, args, conversation=None, interrupt=False):
    print(f"=== {label}")
    before = read(transcript(conversation)) if conversation else None
    resume = ["--conversation", conversation] if conversation else []
    child = subprocess.Popen(
        ["agy", *resume, *args, "--output-format", "stream-json",
         "--input-format", "stream-json", "-p="],
        cwd=cwd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL, text=True, restore_signals=True,
    )
    line = {"event": "user", "message": {"role": "user", "content": prompt}}
    child.stdin.write(json.dumps(line) + "\n")
    child.stdin.close()
    state = {"id": conversation, "init": None, "result": None}

    def pump():
        for out in child.stdout:
            try:
                event = json.loads(out)
            except ValueError:
                continue
            if event.get("event") == "init":
                state["id"] = event.get("conversation_id")
                state["init"] = time.monotonic()
            elif event.get("event") == "result":
                state["result"] = event.get("result")

    reader = threading.Thread(target=pump, daemon=True)
    reader.start()
    deadline = time.monotonic() + WAIT_SECS
    last, appeared, reads, broken, sent = before, None, 0, 0, False
    while child.poll() is None:
        now = time.monotonic()
        if now > deadline:
            child.kill()
            print("killed: still running at the deadline")
            break
        if interrupt and not sent and state["init"] and now - state["init"] > INTERRUPT_AFTER_SECS:
            child.send_signal(signal.SIGINT)
            sent = True
        data = read(transcript(state["id"])) if state["id"] else None
        if data is not None:
            if appeared is None:
                appeared = now
            if last is not None and data != last:
                reads += 1
                broken += not data.startswith(last)
            last = data
        time.sleep(POLL_SECS)
    child.wait()
    reader.join(timeout=5)
    # Anything else would report on a file this process did not write.
    if state["init"] is None:
        sys.exit(f"inconclusive: agy exited {child.returncode} with no init")
    if conversation and state["id"] != conversation:
        sys.exit(f"inconclusive: asked for {conversation}, agy opened {state['id']}")
    result = state["result"] or {}
    if interrupt and not (sent and result.get("finished_reason") == "interrupted"):
        sys.exit(f"inconclusive: SIGINT sent: {sent}, "
                 f"finished_reason: {result.get('finished_reason')}")
    path = transcript(state["id"])
    at_exit = read(path)
    time.sleep(SETTLE_SECS)
    settled = read(path)
    print(f"conversation: {state['id']}  exit: {child.returncode}  "
          f"status: {result.get('status')}  finished: {result.get('finished_reason')}")
    if conversation is None and appeared and state["init"]:
        print(f"file first seen {appeared - state['init']:+.2f}s from init")
    print(f"changed reads while running: {reads}, not extending the read before: {broken}")
    if at_exit is None or settled is None:
        sys.exit(f"no transcript: at exit {at_exit is not None}, "
                 f"{SETTLE_SECS}s later {settled is not None}")
    start = len(before or b"")
    print(f"exit read extends the last one: {at_exit.startswith(last or b'')}")
    print(f"still begins with the bytes before this process: {at_exit.startswith(before or b'')}")
    print(f"changed in the {SETTLE_SECS}s after exit: {settled != at_exit}")
    print(f"ends in a newline: {at_exit.endswith(b'\n')}")
    for r in records(at_exit[start:]):
        extra = f" calls={len(r['tool_calls'])}" if r.get("tool_calls") else ""
        print(f"  {r.get('step_index')} {r.get('source')} {r.get('type')} {r.get('status')}{extra}")
    cut = [r.get("step_index") for r in records(settled) if r.get("truncated_fields")]
    print(f"records with truncated_fields: {cut}")
    return state["id"]


def main():
    if len(sys.argv) > 1 and sys.argv[1] in ("-h", "--help"):
        sys.exit(__doc__)
    args = sys.argv[1:]
    version = subprocess.run(["agy", "--version"], capture_output=True, text=True)
    print(f"agy: {version.stdout.strip()}")
    cwd = SCRATCH / f"transcript-{os.getpid()}"
    cwd.mkdir(parents=True)
    (cwd / "a.txt").write_text("alpha\n")
    (cwd / "b.txt").write_text("".join(f"line {n}\n" for n in range(3000)))
    conversation = turn(
        "fresh, with tool calls",
        "Read a.txt and b.txt in the current directory with your file reading tool, "
        "both in one response if you can, then reply with the first word of each.",
        cwd, args)
    turn("resume", "Reply with the single word: resumed", cwd, args, conversation)
    turn("resume, interrupted",
         "Write the numbers from 1 to 3000, one per line, with no other text.",
         cwd, args, conversation, interrupt=True)
    turn("resume after the interrupt", "Reply with the single word: again",
         cwd, args, conversation)


main()
