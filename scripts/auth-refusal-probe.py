#!/usr/bin/env python3
"""Record a logged-out headless refusal after an agy or grok upgrade.

Run from the checkout on a host with the selected harness installed:
    python3 -I scripts/auth-refusal-probe.py agy
    python3 -I scripts/auth-refusal-probe.py grok

The recording under target/ includes the version, argv, exit and both streams.
Compare it with AGY_AUTH_LINE / AGY_AUTH_TRAILER or GROK_MISSING_LOGIN.
The empty home and allowlisted environment also exclude the session keyring
environment. A mismatch warrants investigation in that setup.
"""

import argparse
import contextlib
import json
import os
import signal
import subprocess
import sys
import tempfile
import uuid
from pathlib import Path

LABEL = "item=L41+L57"


def capture(argv, cwd, env, prompt=None):
    with subprocess.Popen(
        argv, cwd=cwd, env=env, start_new_session=True,
        stdin=subprocess.PIPE if prompt is not None else subprocess.DEVNULL,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    ) as child:
        try:
            stdout, stderr = child.communicate(prompt, timeout=30)
        except subprocess.TimeoutExpired:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(child.pid, signal.SIGKILL)
            # Leaving the context closes the pipes even if a helper escaped the group.
            sys.exit("inconclusive: harness timed out")
        return child.returncode, stdout, stderr


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("harness", choices=("agy", "grok"))
    harness = parser.parse_args().harness
    target = Path.cwd() / "target"
    target.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="auth-home-", dir=target) as scratch:
        root = Path(scratch)
        home, cwd = root / "home", root / "cwd"
        home.mkdir()
        cwd.mkdir()
        env = {"PATH": os.defpath, "LANG": "C.UTF-8", "HOME": str(home)}
        if "PATH" in os.environ:
            env["PATH"] = os.environ["PATH"]
        for kind in ("CONFIG", "DATA", "CACHE", "STATE", "RUNTIME"):
            path = home / kind.lower()
            path.mkdir(mode=0o700)
            env[f"XDG_{kind}_HOME" if kind != "RUNTIME" else "XDG_RUNTIME_DIR"] = str(path)
        env["TMPDIR"] = str(root)
        prompt = None
        if harness == "agy":
            env["AGY_CLI_DISABLE_AUTO_UPDATE"] = "true"
            argv = ["agy", "--no-server", "--output-format", "stream-json",
                    "--input-format", "stream-json", "-p="]
            prompt = (json.dumps({"event": "user", "message": {
                "role": "user", "content": f"{LABEL}. Reply OK."}}) + "\n").encode()
        else:
            grok_home = home / "grok"
            grok_home.mkdir()
            env["GROK_HOME"] = str(grok_home)
            prompt_path = cwd / "prompt"
            prompt_path.write_text(f"{LABEL}. Reply OK.", encoding="utf-8")
            argv = ["grok", "--session-id", str(uuid.uuid4()),
                    "--prompt-file", str(prompt_path), "--output-format", "json",
                    "--permission-mode", "dontAsk", "--sandbox", "read-only"]
        exit_code, version, _ = capture([harness, "--version"], cwd, env)
        if exit_code or not version.strip():
            sys.exit("inconclusive: harness version unavailable")
        exit_code, stdout, stderr = capture(argv, cwd, env, prompt)
        # Discard the streams if the harness appears to have opened a session.
        # A failed invocation alone does not establish that it stayed logged out.
        if (exit_code <= 0 or any(home.rglob("events.jsonl"))
                or any(home.rglob("transcript_full.jsonl"))
                or (harness == "agy" and b'"init"' in stdout)):
            sys.exit(f"inconclusive: {harness} exit {exit_code}, session evidence or unexpected outcome")
        out = Path(tempfile.mkdtemp(prefix=f"{harness}-auth-", dir=target))
        (out / "stdout").write_bytes(stdout)
        (out / "stderr").write_bytes(stderr)
        (out / "version").write_bytes(version)
        (out / "run.json").write_text(json.dumps({
            "label": LABEL, "exit": exit_code, "argv": argv,
            "environment": "empty home and XDG directories, allowlisted variables",
        }, indent=2) + "\n", encoding="utf-8")
        print(f"{LABEL}: {harness} exit {exit_code}, recording in {out}")


if __name__ == "__main__":
    main()
