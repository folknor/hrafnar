#!/usr/bin/env python3
"""One-off probe for hrafnar#144: where pnpm puts its store and lock under
`codex sandbox` in workspace-write, and whether PNPM_CONFIG_HOME can supply a
store below a project's own setting.

Each case gets its own project, XDG directories and runtime directory under
target/pnpm-probe/, so the operator's store, cache and locks are untouched.
Cases run concurrently; each command is bounded by TIMEOUT.
"""

import fcntl
import json
import os
import subprocess
import uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent / "target" / "pnpm-probe" / uuid.uuid4().hex[:8]
TIMEOUT = 45


def case(name, *, home=False, own=None, env_store=False, lock=True, install=False, runtime=True, auth=None, command=None):
    base = ROOT / name
    project = base / "project"
    project.mkdir(parents=True)
    dirs = {k: base / k for k in ("data", "cache", "state", "config", "envstore", "run")}
    for path in dirs.values():
        path.mkdir(mode=0o700)
    store = dirs["data"] / "pnpm" / "store"
    store.mkdir(parents=True)
    locks = dirs["run"] / f"pnpm-store-operation-locks-{os.getuid()}"
    locks.mkdir(mode=0o700)
    package = {"name": "probe", "version": "1.0.0", "private": True}
    if install:
        package["dependencies"] = {"is-number": "7.0.0"}
    (project / "package.json").write_text(json.dumps(package))
    if own:
        (project / "pnpm-workspace.yaml").write_text(f"storeDir: {own}\n")

    env = {k: v for k, v in os.environ.items() if not k.lower().startswith("pnpm_")}
    env.update(
        XDG_DATA_HOME=str(dirs["data"]),
        XDG_CACHE_HOME=str(dirs["cache"]),
        XDG_STATE_HOME=str(dirs["state"]),
    )
    env.pop("XDG_RUNTIME_DIR", None)
    if runtime:
        env["XDG_RUNTIME_DIR"] = str(dirs["run"])
    if home:
        (dirs["config"] / "config.yaml").write_text(f"storeDir: {store}\n")
        env["PNPM_CONFIG_HOME"] = str(dirs["config"])
    if auth:
        target = base / "real-auth.ini"
        if auth == "present":
            target.write_text("//registry.example.test/:_authToken=probe\n")
        (dirs["config"] / "auth.ini").symlink_to(target)
    if env_store:
        env["pnpm_config_store_dir"] = str(dirs["envstore"])

    roots = [store, dirs["cache"], dirs["state"], dirs["envstore"]]
    if lock:
        roots.append(locks)
    command = command or (["pnpm", "install"] if install else ["pnpm", "store", "path"])
    sandbox = [
        "codex", "sandbox",
        "-c", 'sandbox_mode="workspace-write"',
        "-c", "sandbox_workspace_write.network_access=true",
        "-c", "sandbox_workspace_write.writable_roots=" + json.dumps([str(r) for r in roots]),
        "--", *command,
    ]
    try:
        done = subprocess.run(sandbox, cwd=project, env=env, stdin=subprocess.DEVNULL,
                              capture_output=True, text=True, timeout=TIMEOUT)
        code, out = done.returncode, (done.stdout + done.stderr).strip()
    except subprocess.TimeoutExpired:
        code, out = "timeout", ""
    strays = [str(p.relative_to(project)) for p in project.rglob(".pnpm-store")]
    lines = [
        f"== {name}: exit {code}",
        out.replace(str(base), "<case>"),
        f"stores in project: {strays or 'none'}; "
        f"granted store used: {any(store.iterdir())}; locks: {len(list(locks.iterdir()))}",
    ]
    return "\n".join(lines)


def same_tmp():
    """Inode comparison only: nothing is written to /tmp."""
    ask = ["stat", "-c", "%d:%i", "/tmp"]
    inside = subprocess.run(
        ["codex", "sandbox", "-c", 'sandbox_mode="workspace-write"', "--", *ask],
        capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=TIMEOUT)
    outside = subprocess.run(ask, capture_output=True, text=True, timeout=TIMEOUT)
    return (f"== /tmp device:inode inside {inside.stdout.strip()!r} "
            f"outside {outside.stdout.strip()!r} {inside.stderr.strip()}")


def contention(name, runtime):
    """The host holds pnpm's store lock; a sandboxed install must wait for it,
    and finish once it is released. With no runtime directory the lock is the
    real one under /tmp, which has to exist already."""
    base = ROOT / name
    project, store, run = base / "project", base / "data/pnpm/store", base / "run"
    for path in (project, store, base / "cache", base / "state", run):
        path.mkdir(parents=True)
    run.chmod(0o700)
    leaf = f"pnpm-store-operation-locks-{os.getuid()}"
    locks = (run if runtime else Path("/tmp")) / leaf
    if runtime:
        locks.mkdir(mode=0o700)
    elif not (locks / "all-stores.lock").exists():
        return f"== {name}: skipped, no lock file under /tmp"
    (project / "package.json").write_text(
        '{"name":"probe","version":"1.0.0","dependencies":{"is-number":"7.0.0"}}')
    env = {k: v for k, v in os.environ.items() if not k.lower().startswith("pnpm_")}
    env.update(XDG_CACHE_HOME=str(base / "cache"), XDG_STATE_HOME=str(base / "state"),
               pnpm_config_store_dir=str(store))
    env.pop("XDG_RUNTIME_DIR", None)
    roots = [store, base / "cache", base / "state"]
    if runtime:
        env["XDG_RUNTIME_DIR"] = str(run)
        roots.append(locks)
    with open(locks / "all-stores.lock", "a" if runtime else "r") as held:
        fcntl.flock(held, fcntl.LOCK_EX)
        child = subprocess.Popen(
            ["codex", "sandbox", "-c", 'sandbox_mode="workspace-write"',
             "-c", "sandbox_workspace_write.network_access=true",
             "-c", "sandbox_workspace_write.writable_roots=" + json.dumps([str(r) for r in roots]),
             "--", "pnpm", "install"],
            cwd=project, env=env, stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            child.wait(timeout=5)
            waited = False
        except subprocess.TimeoutExpired:
            waited = True
    return f"== {name}: waited {waited}, then exit {child.wait(timeout=TIMEOUT)}"


CASES = [
    ("path-default", {}),
    ("path-config-home", {"home": True}),
    ("path-config-home-own-store", {"home": True, "own": "./own-store"}),
    ("path-config-home-env-store", {"home": True, "env_store": True}),
    ("install-default", {"install": True}),
    ("install-config-home", {"home": True, "install": True}),
    ("install-config-home-no-lock", {"home": True, "install": True, "lock": False}),
    ("install-config-home-own-store", {"home": True, "install": True, "own": "./own-store"}),
    ("install-dangling-auth", {"home": True, "install": True, "auth": "dangling"}),
    ("install-linked-auth", {"home": True, "install": True, "auth": "present"}),
    ("global-write-is-refused", {
        "home": True, "auth": "dangling",
        "command": ["pnpm", "config", "set", "--global", "fetch-retries", "7"]}),
]

with ThreadPoolExecutor(4) as pool:
    jobs = [pool.submit(case, name, **options) for name, options in CASES]
    jobs.append(pool.submit(same_tmp))
    jobs.append(pool.submit(contention, "contention-runtime", True))
    jobs.append(pool.submit(contention, "contention-tmp", False))
    for job in jobs:
        print(job.result(), flush=True)
