#!/usr/bin/env python3
"""Probe how `agy -p --output-format stream-json` answers a signal mid-turn.

Starts a long turn, waits for its `init` event plus a delay, sends the signal,
prints what agy printed and its exit status, then resumes the conversation
once to show whether it survived. Re-run after an agy upgrade.

agy picks its own conversation ids, so the id to resume is read from the
stream: the first string field named like a conversation or session id in
any event. If none is found, the resume step is skipped and says so.

Python rather than sh on purpose: a non-interactive shell starts a background
job with SIGINT ignored, and a child may keep an inherited ignored signal
ignored. hrafnar's keeper starts harnesses with default dispositions, as this
does.

Every wait is bounded, so an agy that never prints `init` or ignores the
signal is reported (and killed) rather than hanging the probe.

usage: scripts/agy-probe-signal.py INT|TERM [delay-secs] [agy args...]
Costs real model turns on the signed-in account.
"""

import json
import queue
import signal
import subprocess
import sys
import threading
import time

INIT_WAIT_SECS = 60
EXIT_WAIT_SECS = 45
RESUME_WAIT_SECS = 120
ID_KEYS = ("conversation_id", "conversationId", "session_id", "sessionId")


def start_agy(prompt, args):
    child = subprocess.Popen(
        ["agy", "-p", prompt, *args, "--output-format", "stream-json"],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        restore_signals=True,
    )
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


def find_id(value):
    """The first conversation-like id anywhere in a decoded event."""
    if isinstance(value, dict):
        for key in ID_KEYS:
            if isinstance(value.get(key), str) and value[key]:
                return value[key]
        value = list(value.values())
    if isinstance(value, list):
        for item in value:
            found = find_id(item)
            if found:
                return found
    return None


def is_init(line):
    try:
        event = json.loads(line)
    except ValueError:
        return False
    return isinstance(event, dict) and event.get("event") == "init"


def summarize(line):
    """An event as printed, long strings cut short; None for text deltas."""
    try:
        event = json.loads(line)
    except ValueError:
        return line
    step = event.get("step_update") if isinstance(event, dict) else None
    if isinstance(step, dict) and step.get("state") == "ACTIVE" and "text_delta" in step:
        return None
    if isinstance(event.get("init"), dict):
        event["init"].pop("tools", None)
    text = json.dumps(event)
    return text if len(text) <= 600 else text[:600] + "..."


def main():
    if len(sys.argv) < 2 or sys.argv[1] not in ("INT", "TERM"):
        sys.exit(__doc__)
    sig = getattr(signal, "SIG" + sys.argv[1])
    delay = float(sys.argv[2]) if len(sys.argv) > 2 else 3.0
    extra = sys.argv[3:]
    version = subprocess.run(["agy", "--version"], capture_output=True, text=True)
    print(f"agy: {version.stdout.strip()}")
    child, lines = start_agy(
        "Write the numbers from 1 to 3000, one per line, with no other text.", extra
    )

    seen = []
    deadline = time.monotonic() + INIT_WAIT_SECS
    init = False
    while not init:
        try:
            line = lines.get(timeout=max(0.0, deadline - time.monotonic()))
        except queue.Empty:
            break
        if line is None:
            break
        seen.append(line)
        init = is_init(line)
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
        print(f"signal: SIG{sys.argv[1]} after init + {delay}s; still running "
              f"{EXIT_WAIT_SECS}s later, killed")
    else:
        print(f"signal: SIG{sys.argv[1]} after init + {delay}s; exited {elapsed:.1f}s later")
    print(f"exit: {child.returncode}")
    print("--- stdout (text deltas and tool list elided)")
    for line in seen + out:
        shown = summarize(line)
        if shown is not None:
            print(shown)
    print("--- stderr")
    print(stderr, end="")

    conversation = None
    for line in seen + out:
        try:
            conversation = find_id(json.loads(line))
        except ValueError:
            continue
        if conversation:
            break
    print("--- resume")
    if not conversation:
        print("no conversation id in the stream; resume skipped")
        return
    print(f"conversation: {conversation}")
    resume, resume_lines = start_agy(
        "Reply with the single word: resumed", ["--conversation", conversation, *extra]
    )
    out, stderr, timed_out = finish(resume, resume_lines, RESUME_WAIT_SECS)
    print(f"resume exit: {resume.returncode}" + (" (killed, timed out)" if timed_out else ""))
    for line in out:
        if '"event":"result"' in line.replace(" ", ""):
            print(summarize(line))
    print(stderr, end="")


main()
