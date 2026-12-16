"""Print what a `claude --print --permission-mode dontAsk` stream says about a
refused tool call, for re-checking reference/claude.md ("Refused calls"):
the `system`/`permission_denied` event, the refused call's `tool_result`
text, the `result` object's `permission_denials`, and everything the stream
carries after its last `result`.

The model is asked to run a command no permission rule allows, a name that
does not exist, so it is refused under `dontAsk`; were it allowed, it would
only fail with "command not found". Costs one short turn; run it
deliberately after a claude upgrade.

Usage: python3 -I scripts/claude_refusal_probe.py [MODEL]"""

import json
import os
import subprocess
import sys
from pathlib import Path

model = sys.argv[1] if len(sys.argv) > 1 else "sonnet"
repo = Path(__file__).resolve().parent.parent
prompt = (
    "Run exactly this shell command with your Bash tool, once: "
    "`hrafnar-refusal-probe-command`. Then reply with one sentence saying "
    "what happened."
)
proc = subprocess.run(
    [
        "claude", "--print", "--permission-mode", "dontAsk",
        "--output-format", "stream-json", "--verbose", "--model", model,
    ],
    input=prompt,
    capture_output=True,
    text=True,
    cwd=repo,
    env=dict(os.environ, CLAUDE_CODE_DISABLE_BACKGROUND_TASKS="1"),
)
events = []
for line in proc.stdout.splitlines():
    if line.strip():
        try:
            events.append(json.loads(line))
        except json.JSONDecodeError:
            events.append({"type": "<not json>", "raw": line[:200]})

print(f"exit: {proc.returncode}, events: {len(events)}")
for event in events:
    if event.get("subtype") == "permission_denied":
        print("permission_denied event:", json.dumps(event))
    message = event.get("message")
    if event.get("type") == "user" and isinstance(message, dict):
        for block in message.get("content") or []:
            if isinstance(block, dict) and block.get("type") == "tool_result":
                print("tool_result:", json.dumps(block.get("content")))
results = [i for i, e in enumerate(events) if e.get("type") == "result"]
if results:
    last = results[-1]
    print("result permission_denials:", json.dumps(events[last].get("permission_denials")))
    trailing = [e.get("type") for e in events[last + 1:]]
    print("after the last result:", trailing or "nothing")
else:
    print("no result event")
