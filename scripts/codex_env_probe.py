#!/usr/bin/env python3
"""Which environment variables does codex hand to the commands it runs?

Backs "What codex passes on of its environment" in reference/codex.md. Each
check is one `codex sandbox` run, which builds the command's environment
under the same policy as a session's shell tool and spends no turn. Every
value is made up, and CODEX_HOME is a scratch directory, so no login is read.

    python3 scripts/codex_env_probe.py

Exits 1 if any check comes out other than reference/codex.md says.
"""

import os
import shutil
import subprocess
import sys
from pathlib import Path

TOKEN = "CLAUDE_CODE_OAUTH_TOKEN"
NAMES = [TOKEN, "OPENAI_API_KEY", "CODEX_API_KEY", "CODEX_ACCESS_TOKEN"]
EXCLUDE = f'shell_environment_policy.exclude=["{TOKEN}"]'
FILTER = f'shell_environment_policy.filters.{TOKEN}="exclude"'
DEFAULTS = "shell_environment_policy.ignore_default_excludes=false"
HOME = Path(__file__).resolve().parent.parent / "target" / "codex-env-probe"


def run(config, given):
    """The names of NAMES a command sees, or codex's error."""
    env = {k: v for k, v in os.environ.items() if k not in NAMES}
    env.update({name: "made-up" for name in given}, CODEX_HOME=str(HOME))
    script = "; ".join(f'[ -z "${{{n}+x}}" ] || echo {n}' for n in NAMES)
    args = [part for value in config for part in ("-c", value)]
    done = subprocess.run(
        ["codex", "sandbox", *args, "--", "sh", "-c", f"{script}; echo ran"],
        env=env, capture_output=True, text=True, timeout=60,
    )
    lines = done.stdout.split()
    if done.returncode != 0 or lines[-1:] != ["ran"]:
        return f"error: {done.stderr.strip()[-200:]}"
    return lines[:-1]


def main():
    version = subprocess.run(["codex", "--version"], capture_output=True, text=True)
    print(version.stdout.strip())
    shutil.rmtree(HOME, ignore_errors=True)
    HOME.mkdir(parents=True)
    rest = [n for n in NAMES if n != TOKEN]
    failed = False

    def check(what, got, good):
        nonlocal failed
        failed |= not good
        print(f"{'ok  ' if good else 'FAIL'} {what}: {got}")

    for what, config, given, expected in [
        ("everything is passed on", [], NAMES, NAMES),
        ("codex's own excludes, off by default", [DEFAULTS], NAMES, []),
        ("exclude leaves one out", [EXCLUDE], NAMES, rest),
        ("so does a filter", [FILTER], NAMES, rest),
        ("a launch without it", [], rest, rest),
    ]:
        got = run(config, given)
        check(what, got, got == expected)
    got = run([EXCLUDE, FILTER], NAMES)
    check("both forms at once are refused", got, "cannot mix" in got)
    (HOME / ".env").write_text(f"{TOKEN}=made-up\n")
    got = run([], [])
    check("$CODEX_HOME/.env restores it", got, got == [TOKEN])
    got = run([EXCLUDE], [])
    check("and exclude still leaves it out", got, got == [])
    shutil.rmtree(HOME)
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
