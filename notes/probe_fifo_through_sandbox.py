#!/usr/bin/env python3
"""One-off probe for hrafnar#18: can a process inside a codex sandbox write a
FIFO that lives outside every writable root, and read a reply FIFO?

Usage:
  notes/probe_fifo_through_sandbox.py serve DIR   (outside the sandbox)
  notes/probe_fifo_through_sandbox.py connect DIR (inside it)

`serve` makes DIR/req and DIR/resp, reads one request, answers, cleans up.
"""
import os
import sys


def serve(d: str) -> None:
    os.makedirs(d, mode=0o700, exist_ok=True)
    for name in ("req", "resp"):
        p = os.path.join(d, name)
        if os.path.exists(p):
            os.unlink(p)
        os.mkfifo(p, 0o600)
    print(f"fifos ready in {d}", flush=True)
    with open(os.path.join(d, "req"), "rb") as req:
        print(f"server got: {req.read()!r}", flush=True)
    with open(os.path.join(d, "resp"), "wb") as resp:
        resp.write(b"pong from outside")
    for name in ("req", "resp"):
        os.unlink(os.path.join(d, name))


def connect(d: str) -> None:
    try:
        with open(os.path.join(d, "req"), "wb") as req:
            req.write(b"ping from inside")
        with open(os.path.join(d, "resp"), "rb") as resp:
            print(f"client got: {resp.read()!r}", flush=True)
    except OSError as e:
        print(f"fifo failed: {e}", flush=True)
        sys.exit(1)


if __name__ == "__main__":
    {"serve": serve, "connect": connect}[sys.argv[1]](sys.argv[2])
