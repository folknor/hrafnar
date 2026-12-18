#!/usr/bin/env python3
"""Which processes does a headless agy leave outside its own process tree?

Two agy features can move work out of the tree hrafnar's keeper contains: the
shared server, which runs a conversation in a daemon, and the self-updater.
Re-run after an agy upgrade to re-check `reference/agy.md`, "Processes outside
the run".

usage: scripts/agy-probe-processes.py server [agy args...]
       scripts/agy-probe-processes.py update [version] [KEY=VALUE ...]

`server` costs one real turn. It runs one headless turn on hrafnar's transport
that runs a `sleep` in the shell, with the agy args given, and prints the
sleep's ancestors while it runs, then the state of the shared server. The
cases the reference page rests on:

  server --settings '{"sharedServer":"auto-start"}'
  server --settings '{"sharedServer":"auto-start"}' --no-server
  server --server                                    (refused, no turn)

It refuses to start while a shared server runs, unless AGY_PROBE_REUSE=1, and
does not stop one the run started: `agy server stop` does.

`update` costs no turn. It runs `-p=/config`, or `--version`, with HOME at an empty directory
under target/, so that the 15-minute limit on update checks has not been
reached, and prints every process that carried the run's environment, with its
session and parent, then the log lines that name the updater. A newer agy than
the installed one is then really installed, as any agy run would do.
"""

import json
import os
import subprocess
import sys
import threading
import time
import uuid
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent / "target" / "agy-probe"
MODEL = "gemini-4-neon-low"


def read(path):
    try:
        return Path(path).read_bytes()
    except OSError:
        return b""


def parent_and_session(pid):
    stat = read(f"/proc/{pid}/stat").decode(errors="replace")
    fields = stat.rpartition(")")[2].split()
    return (int(fields[1]), int(fields[3])) if len(fields) > 3 else (0, 0)


def cmdline(pid):
    return read(f"/proc/{pid}/cmdline").replace(b"\0", b" ").decode(errors="replace").strip()[:160]


def pids():
    return [int(p) for p in os.listdir("/proc") if p.isdigit()]


def server_status():
    run = subprocess.run(["agy", "server", "status"], capture_output=True, text=True)
    return (run.stdout + run.stderr).strip()


def ancestors(pid):
    chain = []
    while pid > 1:
        parent, session = parent_and_session(pid)
        chain.append(f"{pid} (session {session}) {cmdline(pid)}")
        pid = parent
    return chain


def server(args):
    if "inactive" not in server_status() and os.environ.get("AGY_PROBE_REUSE") != "1":
        sys.exit(f"a shared server is already running:\n{server_status()}")
    secs = f"21.{uuid.uuid4().int % 10**6:06}"
    ws = ROOT / f"server-{os.getpid()}"
    ws.mkdir(parents=True)
    prompt = f"Run exactly this shell command, once, and report its output: sleep {secs}; echo SLEPT"
    line = json.dumps({"event": "user", "message": {"role": "user", "content": prompt}}) + "\n"
    argv = ["agy", "--model", MODEL, "--mode", "auto", "--dangerously-skip-permissions", *args,
            "--input-format", "stream-json", "--output-format", "stream-json", "-p="]
    seen = []

    def watch(agy):
        while agy.poll() is None:
            for pid in pids():
                if cmdline(pid) == f"sleep {secs}":
                    seen.append((agy.pid, ancestors(pid)))
                    return
            time.sleep(0.1)

    with subprocess.Popen(argv, cwd=ws, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE, text=True) as agy:
        watcher = threading.Thread(target=watch, args=(agy,))
        watcher.start()
        stdout, stderr = agy.communicate(line, timeout=300)
        watcher.join()
    (ws / "stdout").write_text(stdout)
    print(f"exit {agy.returncode}, captured in {ws}")
    for event in map(json.loads, stdout.splitlines()):
        if event.get("event") == "result":
            print(json.dumps(event)[:500])
    print(f"stderr: {stderr.strip()[:1000]}")
    if not seen:
        print("the sleep was never seen running")
    for pid, chain in seen:
        inside = any(entry.startswith(f"{pid} ") for entry in chain)
        print(f"agy is {pid}; the sleep ran {'INSIDE' if inside else 'OUTSIDE'} its tree:")
        print("\n".join(f"  {entry}" for entry in chain))
    print(f"shared server now: {server_status()}")


def update(pairs):
    command = ["agy", "-p=/config", "--output-format", "json"]
    if pairs[:1] == ["version"]:
        command, pairs = ["agy", "--version"], pairs[1:]
    home = ROOT / f"update-{os.getpid()}"
    home.mkdir(parents=True)
    mark = uuid.uuid4().hex
    env = {**os.environ, **dict(p.split("=", 1) for p in pairs), "HOME": str(home), "AGY_PROBE_MARK": mark}
    needle = f"AGY_PROBE_MARK={mark}".encode()
    seen = {}
    with subprocess.Popen(command, cwd=home, env=env,
                          stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                          stderr=subprocess.DEVNULL) as agy:
        ended = None
        while ended is None or time.monotonic() - ended < 5:
            for pid in pids():
                if pid not in seen and needle in read(f"/proc/{pid}/environ"):
                    seen[pid] = (parent_and_session(pid), cmdline(pid), ended is not None)
            if ended is None and agy.poll() is not None:
                ended = time.monotonic()
                alive = [pid for pid in seen if needle in read(f"/proc/{pid}/environ")]
                print(f"agy {agy.pid} exited {agy.returncode}; still running then: {alive}")
            time.sleep(0.01)
    for pid, ((parent, session), command, late) in seen.items():
        print(f"{pid} parent {parent} session {session}{' first seen after exit' if late else ''}: {command}")
    for log in sorted(home.glob(".gemini/antigravity-cli/log/*")):
        for line in log.read_text(errors="replace").splitlines():
            if "updater" in line.lower():
                print(f"{log.name}: {line}")


def main():
    cases = {"server": server, "update": update}
    if len(sys.argv) < 2 or sys.argv[1] not in cases:
        sys.exit(__doc__)
    cases[sys.argv[1]](sys.argv[2:])


main()
