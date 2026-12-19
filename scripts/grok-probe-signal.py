#!/usr/bin/env python3
"""Probe how grok answers a signal at each stage of a headless turn.

Starts a turn with the argv hrafnar uses, waits for an anchor, sends the
signal, and prints the exit, what grok printed and what the session's
events.jsonl holds. Then resumes the session once to show whether it survived
and whether the model still has what the stopped turn did. Re-run after a
grok upgrade.

Anchors:
  none    no signal: what an undisturbed turn prints
  spawn   DELAY after the process started
  turn    DELAY after `turn_started` was logged
  token   DELAY after `first_token` was logged
  tool    DELAY after `tool_started` was logged
  ended   DELAY after `turn_ended` was logged (with --prompt background: while
          grok waits for the command)

Under a sandbox profile grok re-executes itself through bwrap, so the process
started here becomes a bwrap that does nothing but wait for the real grok, its
only child. `--to` picks which of the two is signalled.

Python rather than sh on purpose: a non-interactive shell starts a background
job with SIGINT ignored, and a child may keep an inherited ignored signal
ignored. hrafnar's keeper starts harnesses with default dispositions, as this
does.

Every wait is bounded, so a grok that ignores the signal is reported (and
killed) rather than hanging the probe. Raw output, and a copy of the session's
log, go to target/grok-probe/<label>-<pid>/ under this script's checkout.

usage: scripts/grok-probe-signal.py INT|TERM|KILL ANCHOR DELAY [options] [-- grok args...]
  --prompt text|tool|background|
                   subagent|short: what the turn does (default text)
  --format FMT     the output format (default json)
  --to WHO         grok (default), or leader: the process that was started
  --sandbox NAME   the sandbox profile, or none (default read-only)
  --grok PATH      the binary (default grok)
  --resume ID      signal a resumed process instead of a fresh one
  --twice SECS     send the signal again SECS after the first
  --background-wait SECS   how long grok waits for background work (default 1200)
  --no-resume      skip the resume that follows
e.g.   scripts/grok-probe-signal.py INT tool 2 --prompt tool
       scripts/grok-probe-signal.py INT spawn 0.3
Costs real model turns on the signed-in account.
"""

import argparse
import json
import os
import signal
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from pathlib import Path

ANCHOR_WAIT_SECS = 90
EXIT_WAIT_SECS = 60
RESUME_WAIT_SECS = 180
CHECKOUT = Path(__file__).resolve().parent.parent
CAPTURE_ROOT = CHECKOUT / "target" / "grok-probe"
GROK_HOME = Path(os.environ.get("GROK_HOME") or Path.home() / ".grok")

PROMPTS = {
    "text": "The code word is PLOVER. Without deliberating, write the numbers from 1 to 3000, "
            "one per line, with no other text. Use no tools.",
    "tool": "The code word is PLOVER. First say the single word STARTING. Then run this exact "
            "shell command in the foreground and wait for it: python3 -c "
            "'import time; time.sleep(45); print(\"napped\")'. Then report what it printed.",
    "background": "The code word is PLOVER. Run this exact shell command as a background "
                  "command: python3 -c 'import time; time.sleep(45); print(\"napped\")'. Do not "
                  "wait for it: end your turn at once with the single word LAUNCHED.",
    "subagent": "First say the single word PREAMBLE. Then spawn one subagent in the foreground (do "
                "not background it) whose whole task is: reply with exactly the word SUBREPLY "
                "and nothing else, using no tools. When it is done, reply with exactly the word "
                "PARENTREPLY.",
    "short": "The code word is PLOVER. Reply with the single word: ready",
}
FOLLOW_UP = ("In one line: what was the code word, and what had you been doing when you "
             "were stopped? Use no tools.")
ANCHOR_EVENT = {"turn": "turn_started", "token": "first_token", "tool": "tool_started",
                "ended": "turn_ended"}


def session_dir(session):
    for cwd in (GROK_HOME / "sessions").glob("*"):
        if (cwd / session).is_dir():
            return cwd / session
    return None


def events(session):
    found = session_dir(session)
    if not found or not (found / "events.jsonl").exists():
        return []
    out = []
    for line in (found / "events.jsonl").read_text(errors="replace").splitlines():
        try:
            out.append(json.loads(line))
        except ValueError:
            out.append({"type": "UNPARSED", "line": line})
    return out


def children(pid):
    """Every thread's children: grok forks its commands off its main thread."""
    found = []
    for task in Path(f"/proc/{pid}/task").glob("*/children"):
        try:
            found += [int(child) for child in task.read_text().split()]
        except OSError:
            pass
    return found


def started(pid):
    """The start time that tells a pid from a later reuse of it."""
    try:
        return Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[19]
    except OSError:
        return None


def comm(pid):
    try:
        return Path(f"/proc/{pid}/comm").read_text().strip()
    except OSError:
        return "gone"


def tree(pid):
    below = [tree(child) for child in children(pid)]
    return f"{comm(pid)}({pid})" + (f"[{' '.join(below)}]" if below else "")


def descendants(pid):
    for child in children(pid):
        yield child
        yield from descendants(child)


class Grok:
    """One headless process, its output stamped as it arrives."""

    def __init__(self, opts, identity, prompt, capture, name):
        prompt_file = capture / f"{name}.prompt"
        prompt_file.write_text(prompt)
        argv = [opts.grok, *identity, "--prompt-file", str(prompt_file),
                "--output-format", opts.format, "--permission-mode", "dontAsk",
                *([] if opts.sandbox == "none" else ["--sandbox", opts.sandbox]),
                "--background-wait-timeout", str(opts.background_wait), *opts.extra]
        env = dict(os.environ, GROK_FOREGROUND_BLOCK_BUDGET_MS="1200000",
                   GROK_MAX_FOREGROUND_BLOCK_MS="1200000")
        self.capture, self.name = capture, name
        self.start = time.monotonic()
        self.child = subprocess.Popen(
            argv, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            cwd=CHECKOUT, env=env, restore_signals=True, start_new_session=True)
        self.out, self.err = [], []
        self.pumps = [
            threading.Thread(target=self.pump, args=(self.child.stdout, self.out), daemon=True),
            threading.Thread(target=self.pump, args=(self.child.stderr, self.err), daemon=True),
        ]
        for pump in self.pumps:
            pump.start()

    def pump(self, pipe, into):
        for line in pipe:
            into.append((time.monotonic() - self.start, line.decode(errors="replace")))

    def target(self, who):
        """The real grok: bwrap's child where there is a bwrap."""
        leader = self.child.pid
        if who == "grok" and comm(leader) == "bwrap" and children(leader):
            return children(leader)[0]
        return leader

    def finish(self, wait_secs):
        """Wait for exit, then end what outlived it; the bool says whether the
        process itself had to be killed."""
        killed = False
        seen = {pid: started(pid) for pid in descendants(self.child.pid)}
        try:
            self.child.wait(timeout=wait_secs)
        except subprocess.TimeoutExpired:
            killed = True
            self.child.kill()
            self.child.wait()
        exited = time.monotonic()
        # What the turn started can take a moment to end behind it.
        time.sleep(0.5)
        for pid, birth in seen.items():
            if birth and started(pid) == birth:
                print(f"outlived the exit, killed: {comm(pid)}({pid})")
                os.kill(pid, signal.SIGKILL)
        for pump in self.pumps:
            pump.join(timeout=5)
        (self.capture / f"{self.name}.stdout").write_text("".join(l for _, l in self.out))
        (self.capture / f"{self.name}.stderr").write_text("".join(l for _, l in self.err))
        return killed, exited

    def show(self):
        try:
            # The json format's one object, on one line.
            whole = json.dumps(json.loads("".join(line for _, line in self.out)))
            out = [(self.out[0][0], whole)]
        except ValueError:
            out = self.out
        err = [(at, line) for at, line in self.err if "isn't enforced" not in line]
        for stream, lines in (("stdout", out), ("stderr", err)):
            print(f"--- {self.name} {stream} ({len(lines)} lines)")
            shown = lines if len(lines) <= 40 else lines[:8] + [(0, "  ...\n")] + lines[-30:]
            for at, line in shown:
                text = line.rstrip("\n")
                print(f"{at:7.2f}s {text[:1500]}{'...' if len(text) > 1500 else ''}")


def show_events(session, since=0):
    print(f"--- events.jsonl: {session_dir(session)}")
    for event in events(session)[since:]:
        kind = event.get("type")
        if kind in ("phase_changed",):
            continue
        rest = {k: v for k, v in event.items() if k not in ("type", "ts")}
        print(f"{event.get('ts', '')[11:23]} {kind} {json.dumps(rest)[:260]}")


def wait_for_anchor(grok, session, since, wanted):
    deadline = time.monotonic() + ANCHOR_WAIT_SECS
    while time.monotonic() < deadline:
        if any(e.get("type") == wanted for e in events(session)[since:]):
            return True
        if grok.child.poll() is not None:
            return False
        time.sleep(0.02)
    return False


def main():
    argv = sys.argv[1:]
    extra = argv[argv.index("--") + 1:] if "--" in argv else []
    argv = argv[:argv.index("--")] if "--" in argv else argv
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("signal", choices=("INT", "TERM", "KILL"))
    parser.add_argument("anchor", choices=("none", "spawn", *ANCHOR_EVENT))
    parser.add_argument("delay", type=float)
    parser.add_argument("--prompt", choices=sorted(PROMPTS), default="text")
    parser.add_argument("--format", default="json")
    parser.add_argument("--grok", default="grok")
    parser.add_argument("--resume")
    parser.add_argument("--to", choices=("grok", "leader"), default="grok")
    parser.add_argument("--sandbox", default="read-only")
    parser.add_argument("--twice", type=float)
    parser.add_argument("--background-wait", type=int, default=1200)
    parser.add_argument("--no-resume", action="store_true")
    opts = parser.parse_args(argv)
    opts.extra = extra
    sig = getattr(signal, "SIG" + opts.signal)

    CAPTURE_ROOT.mkdir(parents=True, exist_ok=True)
    capture = Path(tempfile.mkdtemp(
        prefix=f"{opts.signal}-{opts.anchor}-{opts.prompt}-", dir=CAPTURE_ROOT))
    version = subprocess.run([opts.grok, "--version"], capture_output=True, text=True)
    print(f"grok: {version.stdout.strip()}   captures: {capture}")

    session = opts.resume or str(uuid.uuid4())
    identity = ["--resume", session] if opts.resume else ["--session-id", session]
    since = len(events(session))
    grok = Grok(opts, identity, PROMPTS[opts.prompt], capture, "signalled")
    print(f"session: {session}")

    if opts.anchor in ANCHOR_EVENT:
        if not wait_for_anchor(grok, session, since, ANCHOR_EVENT[opts.anchor]):
            print(f"no {ANCHOR_EVENT[opts.anchor]} was logged")
    if opts.anchor == "none":
        killed, exited = grok.finish(RESUME_WAIT_SECS)
        print(f"no signal; exit {grok.child.returncode} after {exited - grok.start:.2f}s"
              + (" (killed, timed out)" if killed else ""))
    else:
        time.sleep(opts.delay)
        if grok.child.poll() is not None:
            sys.exit("grok had already exited")
        print(f"tree: {tree(grok.child.pid)}")
        target = grok.target(opts.to)
        sent = time.monotonic()
        os.kill(target, sig)
        if opts.twice is not None:
            time.sleep(opts.twice)
            if grok.child.poll() is None:
                os.kill(target, sig)
                print(f"sent again {opts.twice}s later")
        killed, exited = grok.finish(EXIT_WAIT_SECS)
        print(f"SIG{opts.signal} at {sent - grok.start:.2f}s after spawn; "
              + (f"still running {EXIT_WAIT_SECS}s later, killed" if killed
                 else f"exited {exited - sent:.2f}s later with {grok.child.returncode}"))
    grok.show()
    show_events(session, since)
    found = session_dir(session)
    if found:
        print("session files:", sorted(p.name for p in found.iterdir()))
        for name in ("events.jsonl", "updates.jsonl"):
            if (found / name).exists():
                (capture / name).write_bytes((found / name).read_bytes())
    if opts.no_resume:
        return

    since = len(events(session))
    again = Grok(opts, ["--resume", session], FOLLOW_UP, capture, "resume")
    killed, exited = again.finish(RESUME_WAIT_SECS)
    print(f"=== resume: exit {again.child.returncode} after {exited - again.start:.2f}s"
          + (" (killed, timed out)" if killed else ""))
    again.show()
    show_events(session, since)


main()
