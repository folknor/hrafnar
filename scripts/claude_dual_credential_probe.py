#!/usr/bin/env python3
"""Measure which credential Claude Code sends to a custom Messages endpoint.

Run with python3 -I scripts/claude_dual_credential_probe.py.
Uses synthetic values, a fresh home per case and a loopback stub.
Only reports variable names. No model turn or saved login is used.
"""

import http.server
import json
import os
import subprocess
import sys
import tempfile
import threading
import uuid
from pathlib import Path

OAUTH = "CLAUDE_CODE_OAUTH_TOKEN"
KEY = "ANTHROPIC_API_KEY"
LABEL = "item=L41+L57"
VALUES = {OAUTH: "sk-ant-oat01-" + uuid.uuid4().hex, KEY: "sk-ant-api03-" + uuid.uuid4().hex}


class Stub(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        self.send_error(404)

    def do_POST(self):
        if self.path.split("?", 1)[0] != "/v1/messages":
            self.send_error(404)
            return
        self.rfile.read(int(self.headers.get("content-length", "0")))
        headers = (
            (OAUTH, self.headers.get_all("authorization", []), f"Bearer {VALUES[OAUTH]}"),
            (KEY, self.headers.get_all("x-api-key", []), VALUES[KEY]),
        )
        methods = tuple(name for name, actual, expected in headers if actual == [expected])
        unexpected = any(actual and actual != [expected] for _, actual, expected in headers)
        self.server.observations.add((methods, unexpected))
        usage = {"input_tokens": 1, "output_tokens": 1}
        message = {"id": "msg_probe", "type": "message", "role": "assistant",
                   "model": "sonnet", "content": [], "stop_reason": None, "usage": usage}
        events = [
            ("message_start", {"message": message}),
            ("content_block_start", {"index": 0, "content_block": {"type": "text", "text": ""}}),
            ("content_block_delta", {"index": 0, "delta": {"type": "text_delta", "text": "OK"}}),
            ("content_block_stop", {"index": 0}),
            ("message_delta", {"delta": {"stop_reason": "end_turn"}, "usage": usage}),
            ("message_stop", {}),
        ]
        body = "".join(
            f"event: {kind}\ndata: {json.dumps({**data, 'type': kind})}\n\n"
            for kind, data in events
        ).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def probe(target, inputs):
    with tempfile.TemporaryDirectory(prefix="claude-auth-", dir=target) as scratch:
        with http.server.HTTPServer(("127.0.0.1", 0), Stub) as server:
            server.observations = set()
            worker = threading.Thread(target=server.serve_forever)
            worker.start()
            env = {
                "PATH": os.environ.get("PATH", os.defpath),
                "HOME": scratch, "TMPDIR": scratch, "CLAUDE_CONFIG_DIR": scratch,
                "ANTHROPIC_BASE_URL": f"http://127.0.0.1:{server.server_port}",
                "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
                "CLAUDE_CODE_DISABLE_BACKGROUND_TASKS": "1",
                **{name: VALUES[name] for name in inputs},
            }
            try:
                subprocess.run(
                    ["claude", "--print", "--output-format", "stream-json", "--verbose",
                     "--model", "sonnet", "--tools", "", "--strict-mcp-config"],
                    input=f"{LABEL}. Reply OK.", text=True, cwd=scratch, env=env,
                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=45,
                )
            except subprocess.TimeoutExpired:
                sys.exit("inconclusive: Claude timed out")
            finally:
                server.shutdown()
                worker.join()
            return server.observations


def main():
    target = Path(__file__).resolve().parent.parent / "target"
    target.mkdir(exist_ok=True)
    version = subprocess.run(["claude", "--version"], capture_output=True, text=True, check=True)
    print(f"{LABEL}: Claude {version.stdout.strip()}")
    for inputs in ((OAUTH,), (KEY,), (OAUTH, KEY)):
        seen = probe(target, inputs)
        if not seen or any(unexpected for _, unexpected in seen):
            sys.exit(f"inconclusive: {' + '.join(inputs)} sent no request or unexpected headers")
        if len(inputs) == 1 and seen != {(inputs, False)}:
            sys.exit(f"inconclusive: control failed for {inputs[0]}")
        outcomes = [" + ".join(methods) or "neither" for methods, _ in sorted(seen)]
        print(f"{' + '.join(inputs)} -> {', '.join(outcomes)}")


if __name__ == "__main__":
    main()
