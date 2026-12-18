#!/usr/bin/env python3
"""Measure what `codex exec resume` takes from the session and what from its
command line: the directory, the model and effort, and the approval policy.

    python3 scripts/codex_resume_check.py MODEL

Five low-effort turns. A session is started in one directory on MODEL, which
must not be codex's own default, then resumed from another directory: bare,
with `-C` naming it, with an effort and no model, and with `-m MODEL`. The
answers are read from the `turn_context` codex writes for each turn, not from
what the model says.
"""

import json
import pathlib
import subprocess
import sys

BASE = pathlib.Path(__file__).resolve().parent.parent / "target" / "resume-check"
HOME = pathlib.Path("~/.codex").expanduser()


def turn(cwd, args, session=None):
    argv = ["codex", "exec", "--skip-git-repo-check", "--ignore-user-config",
            "--ignore-rules", *args]
    argv += ["resume", session, "--json"] if session else ["--json"]
    proc = subprocess.run(argv, cwd=cwd, input="Reply with the word ok.",
                          capture_output=True, text=True, timeout=300)
    if proc.returncode:
        sys.exit(f"codex exited {proc.returncode}: {proc.stderr[-600:]}")
    for line in proc.stdout.splitlines():
        row = json.loads(line)
        if row.get("type") == "thread.started":
            return row["thread_id"]
    sys.exit("codex named no session")


def contexts(session):
    (path,) = (HOME / "sessions").rglob(f"rollout-*{session}.jsonl")
    rows = (json.loads(line) for line in path.open())
    return [r["payload"] for r in rows if r.get("type") == "turn_context"]


def main():
    (model,) = sys.argv[1:]
    first, second = BASE / "first", BASE / "second"
    for path in (first, second):
        path.mkdir(parents=True, exist_ok=True)
    effort = ["-c", 'model_reasoning_effort="low"']
    cases = [("fresh, in first", first,
              ["-m", model, "-c", 'approval_policy="never"', *effort]),
             ("resumed from second", second, []),
             ("resumed with -C second", second, ["-C", str(second)]),
             ("resumed with effort only", second, effort),
             ("resumed with -m MODEL", second, ["-m", model])]
    session = None
    for label, cwd, args in cases:
        session = turn(cwd, args, session)
        got = contexts(session)[-1]
        print(f"{label:26} cwd={pathlib.Path(got['cwd']).name} "
              f"model={got['model']} effort={got.get('effort')} "
              f"approval={got['approval_policy']}")


if __name__ == "__main__":
    main()
