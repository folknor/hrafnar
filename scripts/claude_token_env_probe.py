#!/usr/bin/env python3
"""Which processes Claude Code starts receive CLAUDE_CODE_OAUTH_TOKEN?

Re-checks reference/claude.md ("Credentials from a Claude Code session"). Runs
`claude --print` the way hrafnar does, with a made-up token in its environment,
against a stub of the Messages API on localhost that asks for one Bash call.
That call, a SessionStart hook and a stdio MCP server each record, for every
variable below, whether it arrived and arrived unchanged. PROBE_CONTROL is an
ordinary variable: it arriving is what makes the token's absence mean anything.

No real credential is used and no model turn is spent: the config directory is
a fresh one under target/, so no saved login is read. Run it after a claude
upgrade.

Usage: python3 -I scripts/claude_token_env_probe.py
"""

import http.server
import json
import os
import subprocess
import sys
import threading
from pathlib import Path

FAKE = "sk-ant-oat01-probe-not-a-real-token-0123456789abcdefghij"
VALUES = {
    "PROBE_CONTROL": "probe-control-value",
    "PROBE_SECRET_TOKEN": "probe-secret-named-value",
    "CLAUDE_CODE_OAUTH_TOKEN": FAKE,
}
repo = Path(__file__).resolve().parent.parent
work = repo / "target" / f"claude-token-env-{os.getpid()}"
config, cwd = work / "config", work / "cwd"
config.mkdir(parents=True)
cwd.mkdir()
seen_auth = set()

recorder = work / "record.py"
recorder.write_text(
    "import json, os, sys\n"
    f"values = {VALUES!r}\n"
    "out = {k: 'absent' if k not in os.environ else\n"
    "       'unchanged' if os.environ[k] == v else 'altered' for k, v in values.items()}\n"
    f"open({str(work)!r} + '/' + sys.argv[1] + '.json', 'w').write(json.dumps(out))\n"
)


def record(who):
    return f"python3 -I {recorder} {who}"


class Stub(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        self.reply(404, "application/json", b"{}")

    def reply(self, code, kind, body):
        self.send_response(code)
        self.send_header("content-type", kind)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("content-length") or 0))
        if not self.path.split("?")[0].endswith("/v1/messages"):
            self.reply(404, "application/json", b"{}")
            return
        seen_auth.add(self.headers.get("authorization") == f"Bearer {FAKE}")
        request = json.loads(raw)
        tools = [t.get("name") for t in request.get("tools") or []]
        called = "tool_result" in json.dumps(request.get("messages"))
        if "Bash" in tools and not called:
            block = {"type": "tool_use", "id": "toolu_probe", "name": "Bash", "input": {}}
            delta = {"type": "input_json_delta", "partial_json": json.dumps(
                {"command": record("bash"), "description": "Record the environment"})}
            stop = "tool_use"
        else:
            block = {"type": "text", "text": ""}
            delta = {"type": "text_delta", "text": "done"}
            stop = "end_turn"
        usage = {"input_tokens": 1, "output_tokens": 1}
        events = [
            {"type": "message_start", "message": {
                "id": "msg_probe", "type": "message", "role": "assistant", "content": [],
                "model": request.get("model"), "stop_reason": None, "stop_sequence": None,
                "usage": usage}},
            {"type": "content_block_start", "index": 0, "content_block": block},
            {"type": "content_block_delta", "index": 0, "delta": delta},
            {"type": "content_block_stop", "index": 0},
            {"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": None},
             "usage": {"output_tokens": 1}},
            {"type": "message_stop"},
        ]
        body = "".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events)
        self.reply(200, "text/event-stream", body.encode())


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Stub)
threading.Thread(target=server.serve_forever, daemon=True).start()
settings = {"hooks": {"SessionStart": [{"hooks": [
    {"type": "command", "command": record("hook")}]}]}}
mcp = {"mcpServers": {"probe": {"command": "sh", "args": ["-c", record("mcp")]}}}
env = {k: v for k, v in os.environ.items()
       if not k.startswith(("CLAUDE", "ANTHROPIC"))}
env.update(VALUES, CLAUDE_CONFIG_DIR=str(config),
           ANTHROPIC_BASE_URL=f"http://127.0.0.1:{server.server_port}",
           CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1",
           CLAUDE_CODE_DISABLE_BACKGROUND_TASKS="1")
version = subprocess.run(["claude", "--version"], capture_output=True, text=True)
print("claude:", version.stdout.strip())
try:
    done = subprocess.run(
        ["claude", "--print", "--output-format", "stream-json", "--verbose",
         "--model", "sonnet", "--allowedTools", "Bash", "--settings", json.dumps(settings),
         "--strict-mcp-config", "--mcp-config", json.dumps(mcp)],
        input="Make the call you are asked for.", capture_output=True, text=True,
        cwd=cwd, env=env, timeout=120)
except subprocess.TimeoutExpired:
    sys.exit("inconclusive: claude did not finish in 120s")
print("exit:", done.returncode)
print("the stub was sent the token as the credential:", sorted(seen_auth) or "no request")
missing, changed = [], []
if seen_auth != {True}:
    changed.append("claude did not use the token as its credential")
for who in ("bash", "hook", "mcp"):
    path = work / f"{who}.json"
    if path.is_file():
        result = json.loads(path.read_text())
        print(f"{who}: {json.dumps(result)}")
        if result["PROBE_CONTROL"] != "unchanged":
            missing.append(f"{who} did not get the control variable")
        if result["PROBE_SECRET_TOKEN"] != "unchanged":
            changed.append(f"{who} did not get PROBE_SECRET_TOKEN")
        if result["CLAUDE_CODE_OAUTH_TOKEN"] != "absent":
            changed.append(f"{who} got the token")
    else:
        missing.append(f"{who} never ran")
if missing:
    print(done.stdout[-1500:], done.stderr[-1500:], sep="\n")
    sys.exit("inconclusive: " + "; ".join(missing))
if changed:
    sys.exit("not as documented: " + "; ".join(changed))
print("as documented")
