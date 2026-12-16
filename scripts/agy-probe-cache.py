#!/usr/bin/env python3
"""Probe how long agy's prompt cache survives an idle conversation.

Starts a fresh conversation the way hrafnar does (one stream-json `user` line
on stdin, `-p=` last, `--model` named), then resumes it with `--conversation`
after each idle gap in turn, every gap counted from the end of the previous
turn. Each turn's cache reads are taken from its own finished
`agent_response` steps, never from `result.usage`, which is the
conversation's running total and would show the first resume's cache hits on
every later turn.

A turn's first step re-reads the whole conversation prefix, so its
`cache_read_tokens` against its `input_tokens` says whether the prefix was
still cached after the gap. Implicit caching is best effort: one miss is a
data point, not a lifetime.

Every turn's argv, stdout and stderr are saved under
`target/agy-probe/cache-<pid>/` in the script's checkout, and a table is
printed at the end.

usage: scripts/agy-probe-cache.py MODEL GAP_MINUTES...
e.g.   scripts/agy-probe-cache.py gemini-4-neon-low 1 5 10 20 40
Costs one real model turn per gap plus one, on the signed-in account.
"""

import json
import os
import subprocess
import sys
import time
from pathlib import Path

CAPTURE_ROOT = Path(__file__).resolve().parent.parent / "target" / "agy-probe"
TURN_WAIT_SECS = 300
FIRST = (
    "Remember the code word ALBATROSS. Reply with only the word: ready"
)
AGAIN = "Reply with only the code word you were asked to remember."


def user(text):
    message = {"event": "user", "message": {"role": "user", "content": text}}
    return json.dumps(message) + "\n"


def turn(out_dir, n, model, conversation, prompt):
    argv = ["agy"]
    if conversation:
        argv += ["--conversation", conversation]
    argv += [
        "--output-format", "stream-json", "--input-format", "stream-json",
        "--model", model, "-p=",
    ]
    with open(os.path.join(out_dir, f"{n}.argv"), "w") as f:
        f.write(json.dumps(argv) + "\n")
    done = subprocess.run(
        argv, input=user(prompt), capture_output=True, text=True,
        timeout=TURN_WAIT_SECS, restore_signals=True,
    )
    with open(os.path.join(out_dir, f"{n}.stdout"), "w") as f:
        f.write(done.stdout)
    with open(os.path.join(out_dir, f"{n}.stderr"), "w") as f:
        f.write(done.stderr)
    steps = {}
    found = None
    result = None
    for line in done.stdout.splitlines():
        try:
            event = json.loads(line)
        except ValueError:
            continue
        if event.get("event") == "init":
            found = event.get("conversation_id")
        step = event.get("step_update") or {}
        if (step.get("step_type") == "agent_response" and step.get("state") == "DONE"
                and isinstance(step.get("usage"), dict)):
            steps[step.get("step_index")] = step["usage"]
        if event.get("event") == "result":
            result = event.get("result") or {}
    return found, steps, result, done.returncode


def main():
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    model = sys.argv[1]
    gaps = [float(g) for g in sys.argv[2:]]
    out_dir = CAPTURE_ROOT / f"cache-{os.getpid()}"
    os.makedirs(out_dir, exist_ok=True)
    version = subprocess.run(["agy", "--version"], capture_output=True, text=True)
    print(f"agy: {version.stdout.strip()}  model: {model}  captures: {out_dir}", flush=True)
    rows = []
    conversation, steps, result, code = turn(out_dir, 0, model, None, FIRST)
    rows.append((0.0, steps, result, code))
    print(f"turn 0 (fresh) exit {code} conversation {conversation} steps {steps}", flush=True)
    if not conversation:
        sys.exit("no conversation id; stopping")
    for n, gap in enumerate(gaps, start=1):
        time.sleep(gap * 60)
        _, steps, result, code = turn(out_dir, n, model, conversation, AGAIN)
        rows.append((gap, steps, result, code))
        print(f"turn {n} after {gap:g} min idle: exit {code} steps {steps}", flush=True)
    print("--- per turn: idle minutes, first own step input/cache_read, status")
    for gap, steps, result, code in rows:
        first = steps[min(steps)] if steps else {}
        print(f"{gap:6g}  input {first.get('input_tokens')}  "
              f"cache_read {first.get('cache_read_tokens')}  "
              f"status {(result or {}).get('status')}  exit {code}")


main()
