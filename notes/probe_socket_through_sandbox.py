#!/usr/bin/env python3
"""One-off probe for hrafnar#18: can a process inside a codex sandbox connect
to a Unix socket that lives outside every writable root?

Usage:
  notes/probe_socket_through_sandbox.py serve PATH   (outside the sandbox)
  notes/probe_socket_through_sandbox.py connect PATH (inside it)

`serve` accepts one connection, prints what the client sent, answers, exits.
"""
import os
import socket
import sys


def serve(path: str) -> None:
    if os.path.exists(path):
        os.unlink(path)
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.bind(path)
    os.chmod(path, 0o600)
    s.listen(1)
    print(f"listening on {path}", flush=True)
    conn, _ = s.accept()
    import struct
    creds = conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize("3i"))
    pid, uid, gid = struct.unpack("3i", creds)
    print(f"peer pid={pid} uid={uid} gid={gid}", flush=True)
    try:
        with open(f"/proc/{pid}/cmdline", "rb") as f:
            print(f"peer cmdline: {f.read().replace(bytes(1), b' ')!r}", flush=True)
        with open(f"/proc/{pid}/status") as f:
            for line in f:
                if line.startswith(("PPid:", "NSpid:")):
                    print(f"peer {line.strip()}", flush=True)
    except OSError as e:
        print(f"cannot read peer /proc: {e}", flush=True)
    print(f"server got: {conn.recv(1024)!r}", flush=True)
    conn.sendall(b"pong from outside")
    conn.close()
    s.close()
    os.unlink(path)


def connect(path: str) -> None:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        s.connect(path)
    except OSError as e:
        print(f"connect failed: {e}", flush=True)
        sys.exit(1)
    s.sendall(b"ping from inside")
    print(f"client got: {s.recv(1024)!r}", flush=True)


if __name__ == "__main__":
    {"serve": serve, "connect": connect}[sys.argv[1]](sys.argv[2])
