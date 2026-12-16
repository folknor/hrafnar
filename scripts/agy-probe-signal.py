#!/usr/bin/env python3
"""Probe how agy answers a signal, mid-turn or before its `init` event.

Starts a long turn the way hrafnar does (one stream-json `user` line on
stdin, `-p=` last), sends the signal either a delay after the `init` event or
a delay after the spawn, prints what agy printed and its exit status, then
resumes the conversation once (if one was opened) to show whether it
survived and whether the resume read from cache. Re-run after an agy upgrade.

Python rather than sh on purpose: a non-interactive shell starts a background
job with SIGINT ignored, and a child may keep an inherited ignored signal
ignored. hrafnar's keeper starts harnesses with default dispositions, as this
does.

Every wait is bounded, so an agy that never prints `init` or ignores the
signal is reported (and killed) rather than hanging the probe.

Every run writes the raw stdout and stderr of the signalled process and of
the resume to target/agy-probe/signal-<pid>/ under this script's checkout,
since the printout elides text deltas and cuts long lines.

usage: scripts/agy-probe-signal.py INT|TERM [init|spawn] [delay-secs] [agy args...]
e.g.   scripts/agy-probe-signal.py INT init 3 --model gemini-4-neon-low
       scripts/agy-probe-signal.py INT spawn 0.3 --model gemini-4-neon-low
       scripts/agy-probe-signal.py INT spawn 0.3 --conversation ID --model ...
(the last signals a resumed process before its `init`)
Costs real model turns on the signed-in account.
"""

import json
import os
import queue
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path

INIT_WAIT_SECS = 60
EXIT_WAIT_SECS = 45
RESUME_WAIT_SECS = 120
CAPTURE_ROOT = Path(__file__).resolve().parent.parent / "target" / "agy-probe"


def save(name, lines, stderr):
    out_dir = CAPTURE_ROOT / f"signal-{os.getpid()}"
    os.makedirs(out_dir, exist_ok=True)
    (out_dir / f"{name}.stdout").write_text("".join(line + "\n" for line in lines))
    (out_dir / f"{name}.stderr").write_text(stderr)
    return out_dir


def user(text):
    message = {"event": "user", "message": {"role": "user", "content": text}}
    return json.dumps(message) + "\n"


def start_agy(prompt, args):
    child = subprocess.Popen(
        ["agy", *args, "--output-format", "stream-json", "--input-format", "stream-json",
         "-p="],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        restore_signals=True,
    )
    child.stdin.write(user(prompt))
    child.stdin.close()
    lines = queue.Queue()

    def pump():
        for line in child.stdout:
            lines.put(line.rstrip("\n"))
        lines.put(None)

    threading.Thread(target=pump, daemon=True).start()
    return child, lines


def drain(lines, until):
    """Every line until EOF or the deadline; the bool says whether EOF came."""
    out = []
    while True:
        try:
            line = lines.get(timeout=max(0.0, until - time.monotonic()))
        except queue.Empty:
            return out, False
        if line is None:
            return out, True
        out.append(line)


def finish(child, lines, wait_secs):
    """Wait for exit and EOF within `wait_secs`, killing the child past it."""
    deadline = time.monotonic() + wait_secs
    out, eof = drain(lines, deadline)
    try:
        child.wait(timeout=max(0.0, deadline - time.monotonic()))
        timed_out = not eof
    except subprocess.TimeoutExpired:
        timed_out = True
    if timed_out:
        child.kill()
        child.wait()
    return out, child.stderr.read(), timed_out


def event_of(line):
    try:
        event = json.loads(line)
    except ValueError:
        return None
    return event if isinstance(event, dict) else None


def summarize(line):
    """An event as printed, long strings cut short; None for text deltas."""
    event = event_of(line)
    if event is None:
        return line
    step = event.get("step_update")
    if isinstance(step, dict) and step.get("state") == "ACTIVE" and "text_delta" in step:
        return None
    if isinstance(event.get("init"), dict):
        event["init"].pop("tools", None)
    text = json.dumps(event)
    return text if len(text) <= 600 else text[:600] + "..."


def own_steps(lines):
    """Each finished `agent_response` step's own usage, by step index."""
    steps = {}
    for line in lines:
        step = (event_of(line) or {}).get("step_update") or {}
        if (step.get("step_type") == "agent_response" and step.get("state") == "DONE"
                and isinstance(step.get("usage"), dict)):
            steps[step.get("step_index")] = step["usage"]
    return steps


def main():
    if len(sys.argv) < 2 or sys.argv[1] not in ("INT", "TERM"):
        sys.exit(__doc__)
    sig = getattr(signal, "SIG" + sys.argv[1])
    anchor = sys.argv[2] if len(sys.argv) > 2 else "init"
    if anchor not in ("init", "spawn"):
        sys.exit(__doc__)
    delay = float(sys.argv[3]) if len(sys.argv) > 3 else 3.0
    extra = sys.argv[4:]
    version = subprocess.run(["agy", "--version"], capture_output=True, text=True)
    print(f"agy: {version.stdout.strip()}")
    child, lines = start_agy(
        "Write the numbers from 1 to 3000, one per line, with no other text.", extra
    )

    seen = []
    init = False
    if anchor == "init":
        deadline = time.monotonic() + INIT_WAIT_SECS
        while not init:
            try:
                line = lines.get(timeout=max(0.0, deadline - time.monotonic()))
            except queue.Empty:
                break
            if line is None:
                break
            seen.append(line)
            init = (event_of(line) or {}).get("event") == "init"
        if not init:
            out, stderr, _ = finish(child, lines, 0)
            print(f"no init within {INIT_WAIT_SECS}s; exit {child.returncode}")
            for line in seen + out:
                shown = summarize(line)
                if shown is not None:
                    print(shown)
            print(stderr, end="")
            sys.exit(1)

    time.sleep(delay)
    sent = time.monotonic()
    child.send_signal(sig)
    out, stderr, timed_out = finish(child, lines, EXIT_WAIT_SECS)
    elapsed = time.monotonic() - sent
    if timed_out:
        print(f"signal: SIG{sys.argv[1]} {delay}s after {anchor}; still running "
              f"{EXIT_WAIT_SECS}s later, killed")
    else:
        print(f"signal: SIG{sys.argv[1]} {delay}s after {anchor}; exited {elapsed:.1f}s later")
    print(f"exit: {child.returncode}")
    print(f"captures: {save('signalled', seen + out, stderr)}")
    print("--- stdout (text deltas and tool list elided)")
    for line in seen + out:
        shown = summarize(line)
        if shown is not None:
            print(shown)
    print("--- stderr")
    print(stderr, end="")

    conversation = None
    for line in seen + out:
        event = event_of(line) or {}
        if event.get("event") == "init":
            conversation = event.get("conversation_id")
            break
    print("--- resume")
    if not conversation:
        print("no init in the stream; resume skipped")
        return
    print(f"conversation: {conversation}")
    # A resumed victim came with its own `--conversation`; the follow-up
    # names the id once.
    rest = []
    skip = False
    for arg in extra:
        if skip:
            skip = False
        elif arg == "--conversation":
            skip = True
        else:
            rest.append(arg)
    resume, resume_lines = start_agy(
        "Reply with the single word: resumed", ["--conversation", conversation, *rest]
    )
    out, stderr, timed_out = finish(resume, resume_lines, RESUME_WAIT_SECS)
    save("resume", out, stderr)
    print(f"resume exit: {resume.returncode}" + (" (killed, timed out)" if timed_out else ""))
    print(f"resume's own steps: {own_steps(out)}")
    for line in out:
        if (event_of(line) or {}).get("event") == "result":
            print(summarize(line))
    print(stderr, end="")


main()
