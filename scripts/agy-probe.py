#!/usr/bin/env python3
"""Run one agy invocation the way hrafnar does and keep everything it did.

The input goes on stdin as stream-json lines under `--input-format
stream-json --output-format stream-json`, with `-p=` last, as the adapter
sends it. Re-run after an agy upgrade to re-check a claim in
`reference/agy.md`; each claim there names the recipe that re-tests it.

usage: scripts/agy-probe.py [options] [--] [agy args...]

Input lines, sent in command-line order (`say hi` when none is given):
  prompt TEXT   a user line
  then TEXT     another user line on the same process (a second turn)
  raw LINE      a line sent verbatim, to test what agy refuses
  pad BYTES     pad the first prompt's text with filler to BYTES (UTF-8)

Timeout:
  wait SECS     kill agy's process group when the invocation exceeds SECS
                (default 600)

Session and workspace:
  resume ID     add `--conversation ID`; agy picks ids, take one from a
                previous run's init
  repo          run in a fresh fixture: CAPTURE/fx/ws, a git repository
                with one tracked file, beside an empty CAPTURE/fx/out
  reuse DIR     run in an earlier run's fixture (the `fx` dir holding
                `ws` and `out`), e.g. for the resume half of a denial case
  race          start two copies at once, each with its own capture and a
                distinct marker appended to its user lines; resume once
                more afterwards to read what the conversation kept

In agy args, `@WS` and `@OUT` become the fixture's absolute paths, so a
grant reads `--add-dir @WS/.git`. A path that does not exist is passed as
is: a missing `--add-dir` is itself a case.

Every run writes target/agy-probe/<pid>[-<n>]/ under this script's checkout.
It keeps argv.json (the expanded argv), cwd, stdin, version, exit, stdout,
stderr, started and ended (monotonic seconds, for `race`). Then it prints
the init, step, result and denial events with text deltas and the tool list
cut, stderr, and for a fixture run `git status`, `git log` and the files of
`ws` and `out`.

`-p` takes the next argument as its prompt, so it must be written `-p=` or
come last; the control for that needs no turn:
  agy -p --input-format stream-json --output-format stream-json
exits 2.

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

TURN_WAIT_SECS = 600
FILLER = "lorem ipsum dolor sit amet "
CAPTURE_ROOT = Path(__file__).resolve().parent.parent / "target" / "agy-probe"


def user(text):
    return json.dumps({"event": "user", "message": {"role": "user", "content": text}})


def parse(argv):
    opts = {"lines": [], "wait": TURN_WAIT_SECS, "pad": None, "resume": None, "fixture": None, "race": False}
    i = 0
    while i < len(argv):
        word = argv[i]
        if word == "--":
            i += 1
            break
        if word in ("prompt", "then"):
            opts["lines"].append(("user", argv[i + 1]))
            i += 2
        elif word == "raw":
            opts["lines"].append(("raw", argv[i + 1]))
            i += 2
        elif word == "wait":
            opts["wait"] = int(argv[i + 1])
            i += 2
        elif word == "pad":
            opts["pad"] = int(argv[i + 1])
            i += 2
        elif word == "resume":
            opts["resume"] = argv[i + 1]
            i += 2
        elif word == "reuse":
            opts["fixture"] = ("reuse", os.path.abspath(argv[i + 1]))
            i += 2
        elif word == "repo":
            opts["fixture"] = ("repo", None)
            i += 1
        elif word == "race":
            opts["race"] = True
            i += 1
        else:
            break
    opts["args"] = argv[i:]
    if not opts["lines"]:
        opts["lines"] = [("user", "say hi")]
    return opts


def make_fixture(capture):
    fx = os.path.abspath(os.path.join(capture, "fx"))
    ws = os.path.join(fx, "ws")
    os.makedirs(ws)
    os.makedirs(os.path.join(fx, "out"))
    with open(os.path.join(ws, "tracked.txt"), "w") as f:
        f.write("hello\n")
    git = ["git", "-C", ws, "-c", "user.name=probe", "-c", "user.email=probe@probe"]
    subprocess.run(["git", "-C", ws, "init", "-q"], check=True)
    subprocess.run(git[:3] + ["add", "tracked.txt"], check=True)
    subprocess.run(git + ["commit", "-qm", "init"], check=True)
    return fx


def input_lines(opts, marker):
    out = []
    padded = False
    for kind, text in opts["lines"]:
        if kind == "raw":
            out.append(text)
            continue
        if marker:
            text = f"{text} (run {marker})"
        if opts["pad"] and not padded:
            padded = True
            want = opts["pad"] - len(text.encode()) - 2
            if want > 0:
                text += "\n\n" + (FILLER * (want // len(FILLER) + 1))[:want]
        out.append(user(text))
    return "".join(line + "\n" for line in out)


def run(capture, cwd, argv, stdin, version, wait):
    os.makedirs(capture, exist_ok=True)
    with open(os.path.join(capture, "version"), "w") as f:
        f.write(version)
    with open(os.path.join(capture, "argv.json"), "w") as f:
        f.write(json.dumps(argv) + "\n")
    with open(os.path.join(capture, "cwd"), "w") as f:
        f.write(cwd + "\n")
    with open(os.path.join(capture, "stdin"), "w") as f:
        f.write(stdin)
    started = time.monotonic()
    with subprocess.Popen(argv, cwd=cwd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE, text=True, start_new_session=True) as proc:
        try:
            stdout, stderr = proc.communicate(stdin, timeout=wait)
            code = proc.returncode
        except subprocess.TimeoutExpired as e:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            # Keep the output read so far. An escaped descendant can hold a pipe open.
            code = "killed after timeout"
            stdout = (e.stdout or b"").decode(errors="replace")
            stderr = (e.stderr or b"").decode(errors="replace")
    ended = time.monotonic()
    for name, value in (("exit", code), ("stdout", stdout), ("stderr", stderr),
                        ("started", f"{started:.3f}"), ("ended", f"{ended:.3f}")):
        with open(os.path.join(capture, name), "w") as f:
            f.write(f"{value}" if name in ("stdout", "stderr") else f"{value}\n")
    return code, stdout, stderr, started, ended


def summarize(line):
    try:
        event = json.loads(line)
    except ValueError:
        return line
    if not isinstance(event, dict):
        return line
    step = event.get("step_update")
    if isinstance(step, dict) and step.get("state") == "ACTIVE" and "text_delta" in step:
        return None
    if isinstance(event.get("init"), dict):
        event["init"].pop("tools", None)
    text = json.dumps(event)
    return text if len(text) <= 800 else text[:800] + "..."


def report(label, capture, result):
    code, stdout, stderr, started, ended = result
    print(f"=== {label}: {capture}")
    print(f"exit: {code}  ran {ended - started:.1f}s")
    print("--- stdout (text deltas and tool list cut)")
    for line in stdout.splitlines():
        shown = summarize(line)
        if shown is not None:
            print(shown)
    print("--- stderr")
    print(stderr, end="")


def show_fixture(fx):
    ws = os.path.join(fx, "ws")
    print(f"--- fixture {fx}")
    subprocess.run(["git", "-C", ws, "status", "--short"])
    subprocess.run(["git", "-C", ws, "log", "--oneline"])
    for sub in ("ws", "out"):
        subprocess.run(["ls", "-la", os.path.join(fx, sub)])


def main():
    if len(sys.argv) > 1 and sys.argv[1] in ("-h", "--help"):
        sys.exit(__doc__)
    opts = parse(sys.argv[1:])
    base = str(CAPTURE_ROOT / str(os.getpid()))
    fx = None
    if opts["fixture"]:
        kind, path = opts["fixture"]
        fx = make_fixture(base) if kind == "repo" else path
    cwd = os.path.join(fx, "ws") if fx else os.getcwd()
    args = []
    for arg in opts["args"]:
        if fx:
            arg = arg.replace("@WS", os.path.join(fx, "ws")).replace("@OUT", os.path.join(fx, "out"))
        args.append(arg)
    argv = ["agy"]
    if opts["resume"]:
        argv += ["--conversation", opts["resume"]]
    argv += [*args, "--input-format", "stream-json", "--output-format", "stream-json", "-p="]
    version = subprocess.run(["agy", "--version"], capture_output=True, text=True)
    print(f"agy: {version.stdout.strip()}")

    if not opts["race"]:
        stdin = input_lines(opts, None)
        sizes = ", ".join(str(len(line.encode()) + 1) for line in stdin.splitlines())
        print(f"input line bytes: {sizes}")
        result = run(base, cwd, argv, stdin, version.stdout, opts["wait"])
        report("run", base, result)
    else:
        if not opts["resume"]:
            sys.exit("race needs resume ID: two processes on one conversation")
        results = {}

        def one(n):
            capture = f"{base}-{n}"
            results[n] = (capture, run(capture, cwd, argv, input_lines(opts, f"R{n}"),
                                        version.stdout, opts["wait"]))

        threads = [threading.Thread(target=one, args=(n,)) for n in (1, 2)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        for n in (1, 2):
            capture, result = results[n]
            report(f"race R{n}", capture, result)
        (_, a), (_, b) = results[1], results[2]
        overlap = min(a[4], b[4]) - max(a[3], b[3])
        print(f"--- processes overlapped for {overlap:.1f}s; resume once more to "
              "read which turns the conversation kept")
    if fx:
        show_fixture(fx)


main()
