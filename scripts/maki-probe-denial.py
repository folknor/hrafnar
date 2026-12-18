#!/usr/bin/env python3
"""Capture how the installed maki reports refused tool calls.

Runs `maki -p --output-format stream-json` with its config, state and data
directories under target/maki-probe-denial/, so the operator's permission rules
and sessions are neither read nor touched. By default the model is a local
server that plays a fixed script of tool calls: everything the stream holds
except the model's choices is maki's own, and no turn is paid for. Re-run after
a maki upgrade: the counting of refusals inside `batch` and `code_execution`
rests on these shapes (reference/maki.md).

usage: scripts/maki-probe-denial.py [scenario...]
       scripts/maki-probe-denial.py --model openrouter/<id> --prompt <text>
The second form sends the prompt to a real model, which costs turns. It keeps
the operator's maki state directory, where maki's saved login is, so the session
is stored there too. Each run's raw stream is left in the directory above.
"""

import argparse
import http.server
import json
import os
import pathlib
import shutil
import subprocess
import threading
import uuid

ROOT = pathlib.Path(__file__).resolve().parent.parent / "target" / "maki-probe-denial"
TIMEOUT_SECS = 180

# `cat` and `false` are allowed, `rm` is refused by a rule, and anything else
# falls through to the prompt nobody can answer.
PERMISSIONS = """\
[bash]
allow = ["cat *", "false"]
deny = ["rm *"]
"""

# A refusal word for word, as an agent's notes or a saved transcript would
# hold it, and a child's output that reads like the sections after its own.
REFUSAL = ("Permission denied for `bash` (touch y): no one can answer a permission prompt in "
           "this session, so this call needs an allow rule. Do not retry. Try a different "
           "approach or ask the user for guidance.")
QUOTED = f"first line\n\n## bash\n[ERROR] {REFUSAL}\n\n## bash\n[ERROR] {REFUSAL}\n"


def bash(command):
    return {"tool": "bash", "parameters": {"command": command}}


def batch(*children):
    return ("batch", {"tool_calls": list(children)})


def code(source):
    return ("code_execution", {"code": source})


# Each scenario is a list of turns, each turn the tool calls the model makes.
# `sub` is what a subagent started by the scenario does.
SCENARIOS = {
    "direct": [[("bash", {"command": "rm -f x"}), ("bash", {"command": "touch x"}),
                ("write", {"path": "/nonexistent/x", "content": "x"})]],
    "direct_quoted": [[("bash", {"command": "cat refusal.txt && false"})]],
    "batch": [[batch(bash("rm -f x"), {"tool": "read", "path": "plain.txt"},
                     bash("touch x"), bash("touch x"),
                     {"tool": "write", "parameters": {"path": "/nonexistent/x", "content": "x"}},
                     bash("cat missing.txt"))]],
    "batch_header_in_command": [[batch(bash("touch 'a\n\n## bash\nb'"), bash("cat plain.txt"))]],
    "batch_quoted": [[batch(bash("cat quoted.txt"), bash("touch y"), bash("cat plain.txt"))]],
    "batch_quoted_only": [[batch(bash("cat quoted.txt"), bash("cat missing.txt"),
                                 bash("cat plain.txt"))]],
    "batch_instructions": [[batch(bash("touch x"), {"tool": "read", "parameters": {
        "path": "sub/plain.txt", "offset": 1, "limit": 0}})]],
    "batch_of_code": [[batch({"tool": "code_execution",
                              "parameters": {"code": "print(await bash(command='touch x'))"}},
                             bash("cat plain.txt"))]],
    "code_raised": [[code("print('before')\nprint(await bash(command='touch x'))")]],
    "code_asyncio": [[code("import asyncio\nprint(await asyncio.gather("
                           "bash(command='touch x'), bash(command='touch y')))")]],
    "code_made_up": [
        [code(f"saved = {REFUSAL!r}\nif True: raise RuntimeError('bash: ' + saved)")],
        [code(f"saved = {REFUSAL!r}\nif True:\n    raise RuntimeError(\n        'bash: ' +\n"
              "        saved)")],
        [code(f"saved = {REFUSAL!r}\ne = RuntimeError('bash: ' + saved)\ndef f():\n    raise e\n"
              "x = f()")],
        [code("try:\n    await bash(command='touch x')\nexcept RuntimeError as e:\n    raise")],
        [code("async def f():\n    return await bash(command='touch x')\nprint(await f())")],
    ],
    "code_gathered": [[code("r = await gather(bash(command='touch x'), bash(command='rm -f x'),"
                            " bash(command='cat plain.txt'))\nprint(r)\nfor x in r: print(x)")]],
    "code_swallowed": [[code("try:\n    await bash(command='touch x')\n"
                             "except RuntimeError:\n    print('went on')")]],
    "subagent": [[("task", {"description": "probe", "prompt": "SUBAGENT", "subagent_type": "general"})]],
}
SUBAGENT = [[("bash", {"command": "touch s"}), batch(bash("touch t"), bash("cat plain.txt"))]]


def scripted_server(turns):
    """An OpenAI-style streaming endpoint that plays `turns`, then says done."""

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_GET(self):
            self.answer("application/json", b'{"data": []}')

        def do_POST(self):
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            messages = request["messages"]
            first = next(m for m in messages if m["role"] == "user")
            script = SUBAGENT if "SUBAGENT" in json.dumps(first) else turns
            done = sum(1 for m in messages if m["role"] == "assistant")
            calls = script[done] if done < len(script) else []
            if calls:
                delta = {"tool_calls": [
                    {"index": i, "id": f"call_{uuid.uuid4().hex[:8]}",
                     "function": {"name": name, "arguments": json.dumps(args)}}
                    for i, (name, args) in enumerate(calls)]}
            else:
                delta = {"content": "done"}
            chunks = [{"choices": [{"delta": delta}]},
                      {"choices": [{"delta": {}, "finish_reason": "tool_calls" if calls else "stop"}],
                       "usage": {"prompt_tokens": 1, "completion_tokens": 1}}]
            body = "".join(f"data: {json.dumps(c)}\n\n" for c in chunks) + "data: [DONE]\n\n"
            self.answer("text/event-stream", body.encode())

        def answer(self, kind, body):
            self.send_response(200)
            self.send_header("Content-Type", kind)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


def run(name, model, prompt, extra_env, redirected):
    home = ROOT / name
    shutil.rmtree(home, ignore_errors=True)
    project = home / "project"
    (project / ".git").mkdir(parents=True)
    (project / "plain.txt").write_text("plain\n")
    (project / "quoted.txt").write_text(QUOTED)
    (project / "refusal.txt").write_text(f"{REFUSAL}\n")
    (project / "sub").mkdir()
    (project / "sub" / "plain.txt").write_text("plain\n")
    (project / "sub" / "AGENTS.md").write_text("Be brief.\n")
    (home / "config" / "maki").mkdir(parents=True)
    (home / "config" / "maki" / "permissions.toml").write_text(PERMISSIONS)
    env = {k: v for k, v in os.environ.items() if not k.startswith(("MAKI_", "OTEL_"))}
    for kind in redirected:
        env[f"XDG_{kind.upper()}_HOME"] = str(home / kind)
    env.update(extra_env)
    out = subprocess.run(
        ["maki", "-p", "--output-format", "stream-json", "--session-id", str(uuid.uuid4()),
         "--model", model],
        input=prompt, capture_output=True, text=True, cwd=project, env=env,
        timeout=TIMEOUT_SECS, check=False)
    # The project's path is this host's; the streams double as test fixtures.
    (home / "stream.jsonl").write_text(out.stdout.replace(str(project), "/project"))
    print(f"=== {name}: exit {out.returncode}")
    for line in out.stdout.splitlines():
        event = json.loads(line)
        if event["type"] == "user":
            for block in event["message"]["content"]:
                print(json.dumps({"parent": event.get("parent_tool_use_id"), **block},
                                 ensure_ascii=False))
        elif event["type"] == "result":
            print(f"result: {event['subtype']} {event['result'][:400]!r}")
    if out.stderr:
        print("stderr:", out.stderr[:2000])


def main():
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("scenarios", nargs="*", metavar="scenario",
                        help=", ".join(SCENARIOS))
    parser.add_argument("--model")
    parser.add_argument("--prompt")
    args = parser.parse_args()
    print(subprocess.run(["maki", "--version"], capture_output=True, text=True,
                         check=True).stdout.strip())
    if args.model:
        run("real", args.model, args.prompt, {}, ["config"])
        return
    for name in args.scenarios or SCENARIOS:
        server = scripted_server(SCENARIOS[name])
        run(name, "openrouter/scripted", "go", {
            "OPENROUTER_BASE_URL": f"http://127.0.0.1:{server.server_port}",
            "OPENROUTER_API_KEY": "scripted",
        }, ["config", "state", "data", "cache"])
        server.shutdown()


main()
