#!/usr/bin/env python3
"""Probe how `claude --print` handles background work, timeouts and failures.

The evidence behind claude's forced environment and its reader's `Background`
(`reference/claude.md`, "Background work"). Re-run after a Claude Code upgrade: each
probe costs a real turn, and the long ones take a minute or more.

Each probe launches claude the way `hrafnar` does (fresh --session-id, --print,
--permission-mode dontAsk, prompt on stdin, cwd = this repo) but, by default,
with --output-format stream-json so every event is visible with its arrival
time. The background commands are `python3 -c ...` rather than `sleep` so that
an allowlist naming `Bash(python3 *)` lets a dontAsk run execute them.

Output lands in target/claude-probes/<probe>[-<tag>]/:

  events.jsonl      each stdout line, prefixed by seconds since launch
  stderr.txt        stderr
  summary.txt       exit code, wall time, leftover marker processes, transcript
  transcript.jsonl  a copy of claude's on-disk session transcript, if found

Usage: claude_background_probe.py <probe> [--format=text|json|stream-json]
           [--tag=T] [--signal=INT|TERM [--after-result]] [KEY=VALUE ...]
           [extra claude args...]

--signal sends that signal to the claude process (not its group) once the
probe's command is running, the way `hrafnar interrupt` and a signalled `hrafnar`
do; resume the printed session afterwards to check it survived.

--format picks claude's --output-format (default stream-json, which adds
--verbose). KEY=VALUE pairs are set in claude's environment - `hrafnar` sets
CLAUDE_CODE_DISABLE_BACKGROUND_TASKS=1 and BASH_DEFAULT_TIMEOUT_MS /
BASH_MAX_TIMEOUT_MS, so pass those to reproduce a `hrafnar` run and leave them
out to see claude's own defaults. --tag names the output directory, so variants
of one probe do not collide.

--after-result sends the signal 5s after the first result instead.

What the Stop hook probes showed on Claude Code 2.1.358. Pass SHEPR_ENV= when
running them from a shepr pane, whose own Stop hook would run beside theirs:

  stop-hook           --signal=INT: exit 0 and a success with an empty result,
                      terminal_reason "stop_hook_prevented", stop_reason
                      "end_turn". The reply was printed before the hook ran.
  stop-hook-async     claude waited for the hook; the same on --signal=INT.
  stop-hook-blocks    the feedback a synthetic user event, then a second reply
                      and one result, the second reply's.
  stop-hook-ends      the interrupted run's fields, with the reply as result.

What the rest showed on Claude Code 2.1.353, defaults unless stated:

  bg-bash-natural     the model backgrounded the command, said it would report
                      when it finished and ended its turn with a result; claude
                      waited, woke it, and printed a second result.
  bg-bash-walkaway    the same. With --signal=INT --after-result: the command
                      killed, exit 0, no second result. With background
                      disabled the Bash tool has no run_in_background
                      parameter at all.
  subagent-timeout    the subagent's command moved to the background at its
                      timeout and was killed when the subagent ended; exit 0.
                      With background disabled: killed at the timeout, and the
                      subagent told so.
  bg-agent-walkaway   --signal=INT: the result claude had held back while the
                      subagent ran, a success, then exit 0.
  bg-agent-wake       --signal=INT: the held result, then the aborted one.
  bg-agent-parked     the subagent's command killed 5s after the last result,
                      which was an interim reply; exit 0.
  bg-agent-resumed    waiting_task_ids emptied when the subagent started again;
                      three results, the last the answer.
  bg-bash-stopped     the emptied task list came before TaskStop's result.
  cron-walkaway       with or without background disabled: claude exited at its
                      result and dropped the job.
  wakeup-walkaway     no ScheduleWakeup tool, which that host's settings deny.
  monitor-walkaway    background disabled: no Monitor tool.

And on 2.1.284:

  bg-agent-walkaway   waited for the background subagent, woke the model with
                      its result in a second turn; json/text output carry only
                      that last turn's result.
  long-foreground     background disabled: killed at Bash's 2-minute default
                      timeout (the model's own `timeout` was denied by the
                      allowlist); with BASH_DEFAULT_TIMEOUT_MS raised, it ran to
                      completion.
  bad-model           (pass --model no-such-model-xyz) exit 1 with a result
                      object: is_error true, subtype "success", the session id,
                      and a transcript on disk.
  mid-command         --signal=INT: exit 0 within 0.1s, the command killed, a
                      result object with is_error true, subtype
                      "error_during_execution", terminal_reason "aborted_tools"
                      and the session id; the session resumed normally.
                      --signal=TERM: exit 143, the command killed, nothing on
                      stdout; the session still resumed.
"""

import glob
import json
import os
import shutil
import subprocess
import sys
import threading
import time
import uuid

REPO = os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))

PY_SLEEP = "python3 -c \"import time; time.sleep({secs}); print('{marker}')\""

PREAMBLE = "This is a harness probe, not a review. Do not edit any file.\n\n"

PROBES = {
    # The natural shape: nothing tells the model to walk away. What does an
    # unsteered model do with a long command it is asked to background?
    "bg-bash-natural": (
        PREAMBLE
        + "Run this command in the background, and when it finishes, report the "
        "exact text it printed:\n\n"
        + PY_SLEEP.format(secs=60, marker="PROBE-C-DONE")
    ),
    # The model is told to background a command and end its turn at once. Does
    # claude --print exit, wait for the task, or wake the model with its result?
    "bg-bash-walkaway": (
        PREAMBLE
        + "Use the Bash tool with run_in_background set to true to start exactly "
        "this command:\n\n"
        + PY_SLEEP.format(secs=60, marker="PROBE-A-DONE")
        + "\n\nThen immediately end your turn, replying with only the word "
        "LAUNCHED. Do not wait for the command, and do not check its output. "
        "If you are later given its result, reply with the exact text it printed."
    ),
    # Same, with a background subagent.
    "bg-agent-walkaway": (
        PREAMBLE
        + "Use the Agent tool with run_in_background set to true to launch one "
        "general-purpose subagent with this task: \"Run exactly this command "
        "with the Bash tool in the foreground and report the exact text it "
        "printed: "
        + PY_SLEEP.format(secs=45, marker="PROBE-B-DONE")
        + "\"\n\nThen immediately end your turn, replying with only the word "
        "LAUNCHED. Do not wait for the subagent. If you are later given its "
        "result, reply with the exact text it reported."
    ),
    # A background subagent that itself waits on a background command, so for a
    # while neither of them is running a turn. Does the stream still say so?
    "bg-agent-parked": (
        PREAMBLE
        + "Use the Agent tool with run_in_background set to true to launch one "
        "general-purpose subagent with this task: \"Use the Bash tool with "
        "run_in_background set to true to start exactly this command: "
        + PY_SLEEP.format(secs=30, marker="PROBE-K-DONE")
        + " Then end your turn at once, replying with only the word STARTED. When "
        "you are given its result, read its output file and reply with the exact "
        "text it printed.\"\n\nThen immediately end your turn, replying with only "
        "the word LAUNCHED. Do not wait for the subagent. If you are later given "
        "its result, reply with the exact text it reported."
    ),
    # The same with a command short enough for the subagent to be resumed: does
    # the list of waiting subagents empty again?
    "bg-agent-resumed": (
        PREAMBLE
        + "Use the Agent tool with run_in_background set to true to launch one "
        "general-purpose subagent with this task: \"Use the Bash tool with "
        "run_in_background set to true to start exactly this command: "
        + PY_SLEEP.format(secs=4, marker="PROBE-J-DONE")
        + " Then end your turn at once, replying with only the word STARTED. When "
        "you are given its result, read its output file and reply with the exact "
        "text it printed.\"\n\nThen immediately end your turn, replying with only "
        "the word LAUNCHED. Do not wait for the subagent. If you are later given "
        "its result, reply with the exact text it reported."
    ),
    # The turn a background subagent's report starts, long enough to signal
    # claude in the middle of; use with --signal. Which results are printed?
    "bg-agent-wake": (
        PREAMBLE
        + "Use the Agent tool with run_in_background set to true to launch one "
        "general-purpose subagent with this task: \"Reply with only the word "
        "READY.\"\n\nThen immediately end your turn, replying with only the word "
        "LAUNCHED. Do not wait for the subagent. When you are later given its "
        "report, run exactly this command in the foreground and report the exact "
        "text it printed:\n\n"
        + PY_SLEEP.format(secs=30, marker="PROBE-H-DONE")
    ),
    # A background command the model stops itself: does its end come before the
    # tool result, so that the model's last message is known to follow it?
    "bg-bash-stopped": (
        PREAMBLE
        + "Use the Bash tool with run_in_background set to true to start exactly "
        "this command:\n\n"
        + PY_SLEEP.format(secs=60, marker="PROBE-T-DONE")
        + "\n\nThen stop it with the TaskStop tool, and then end your turn, "
        "replying with only the word STOPPED."
    ),
    # A foreground subagent's command that reaches Bash's timeout. Pass
    # BASH_DEFAULT_TIMEOUT_MS=5000 so it does.
    "subagent-timeout": (
        PREAMBLE
        + "Use the Agent tool to launch one general-purpose subagent, in the "
        "foreground (run_in_background false), with this task: \"Run exactly this "
        "command with the Bash tool, passing no timeout and no run_in_background, "
        "then report at once what the tool returned, without waiting for "
        "anything: "
        + PY_SLEEP.format(secs=40, marker="PROBE-E-DONE")
        + "\"\n\nThen report exactly what the subagent told you."
    ),
    # A Monitor watch, which CLAUDE_CODE_DISABLE_BACKGROUND_TASKS leaves on.
    "monitor-walkaway": (
        PREAMBLE
        + "Use the Monitor tool (find it with ToolSearch if it is not listed) to "
        "watch exactly this command:\n\n"
        + PY_SLEEP.format(secs=30, marker="PROBE-M-DONE")
        + "\n\nThen immediately end your turn, replying with only the word "
        "WATCHING. When the watch reports, reply with the exact text it reported. "
        "If there is no Monitor tool, reply NO MONITOR."
    ),
    # A job scheduled in the session, which CLAUDE_CODE_DISABLE_BACKGROUND_TASKS
    # leaves on. Does claude --print wait for it, and does the stream say so?
    "cron-walkaway": (
        PREAMBLE
        + "Use the CronCreate tool (find it with ToolSearch if it is not listed) "
        "to schedule a one-shot job (recurring false) that fires two minutes from "
        "now, with exactly this prompt: Reply with exactly PROBE-R-DONE\n\n"
        "Run `date` first if you need the time. Then immediately end your turn, "
        "replying with only the word SCHEDULED. If there is no CronCreate tool, "
        "reply NO CRON."
    ),
    # A wakeup the model sets for itself, which claude's changelog (2.1.292)
    # says a one-shot run waits for.
    "wakeup-walkaway": (
        PREAMBLE
        + "Use the ScheduleWakeup tool (find it with ToolSearch if it is not "
        "listed) to wake yourself in 60 seconds, with exactly this prompt: Reply "
        "with exactly PROBE-W-DONE\n\nThen immediately end your turn, replying with "
        "only the word SCHEDULED. If there is no ScheduleWakeup tool, reply NO "
        "WAKEUP."
    ),
    # Longer than Bash's default 2-minute timeout, with no mention of background
    # or timeouts.
    "long-foreground": (
        PREAMBLE
        + "Run this command and report the exact text it printed:\n\n"
        + PY_SLEEP.format(secs=150, marker="PROBE-D-DONE")
    ),
    # A launch failure, given an unknown --model: exit code, and does the output
    # still name a session?
    "bad-model": "Reply with exactly: HELLO",
    # A foreground command long enough to signal claude in the middle of; use
    # with --signal.
    "mid-command": (
        PREAMBLE
        + "Run this command and report the exact text it printed:\n\n"
        + PY_SLEEP.format(secs=90, marker="PROBE-S-DONE")
    ),
    # A Stop hook that outlasts the reply. What does the stream hold before the
    # hook is done, and what does --signal=INT during it print?
    "stop-hook": PREAMBLE + "Reply with exactly: HELLO",
    # The same hook registered with asyncRewake: does --print wait for it?
    "stop-hook-async": PREAMBLE + "Reply with exactly: HELLO",
    # A Stop hook that sends the model back to work once: how does the stream
    # tell the reply it refused from the last one?
    "stop-hook-blocks": PREAMBLE + "Reply with exactly: HELLO",
    # A Stop hook that ends the run itself (`continue: false`): is its result
    # the interrupted one's?
    "stop-hook-ends": PREAMBLE + "Reply with exactly: HELLO",
}


def stop_hook(command, **fields):
    hook = {"type": "command", "command": command, **fields}
    return ["--settings", json.dumps({"hooks": {"Stop": [{"hooks": [hook]}]}})]


# Arguments a probe always passes to claude.
PROBE_ARGS = {
    "stop-hook": stop_hook(PY_SLEEP.format(secs=12, marker="PROBE-X-DONE")),
    "stop-hook-async": stop_hook(
        PY_SLEEP.format(secs=12, marker="PROBE-Y-DONE"), asyncRewake=True
    ),
    "stop-hook-ends": stop_hook(
        "echo '{\"continue\": false, \"stopReason\": \"PROBE-V-DONE\"}'"
    ),
    "stop-hook-blocks": stop_hook(
        "python3 -c \"import json, sys, time; "
        "again = json.load(sys.stdin)['stop_hook_active']; "
        "time.sleep(0 if again else 5); "
        "again or sys.exit('PROBE-Z-DONE: now reply with exactly: GOODBYE') \" "
        "|| exit 2"
    ),
}

# The marker each probe's command prints, which is also how its running
# command is found in the process table.
MARKERS = {
    "bg-bash-natural": "PROBE-C-DONE",
    "bg-bash-walkaway": "PROBE-A-DONE",
    "bg-agent-walkaway": "PROBE-B-DONE",
    "bg-agent-parked": "PROBE-K-DONE",
    "bg-agent-resumed": "PROBE-J-DONE",
    "bg-agent-wake": "PROBE-H-DONE",
    "bg-bash-stopped": "PROBE-T-DONE",
    "subagent-timeout": "PROBE-E-DONE",
    "monitor-walkaway": "PROBE-M-DONE",
    "cron-walkaway": "PROBE-R-DONE",
    "wakeup-walkaway": "PROBE-W-DONE",
    "long-foreground": "PROBE-D-DONE",
    "mid-command": "PROBE-S-DONE",
    "stop-hook": "PROBE-X-DONE",
    "stop-hook-async": "PROBE-Y-DONE",
    "stop-hook-blocks": "PROBE-Z-DONE",
    "stop-hook-ends": "PROBE-V-DONE",
}


def signal_when_running(proc, marker, sig, log, waiting):
    """Send `sig` to claude alone once the probe's command appears, or, given
    `waiting`, 5s after the first `result` sets it."""
    import signal as signal_mod

    start = time.monotonic()
    while proc.poll() is None:
        if waiting is not None:
            due = waiting.wait(0.5)
            if due:
                time.sleep(5)
        else:
            due = any(marker in line for line in leftover_markers())
        if due and proc.poll() is None:
            proc.send_signal(getattr(signal_mod, f"SIG{sig}"))
            log.append(f"SIG{sig} sent {time.monotonic() - start:.1f}s after launch")
            return
        time.sleep(0.5)
    log.append(f"claude exited before the command started; SIG{sig} not sent")


def find_transcript(session_id):
    pattern = os.path.expanduser(f"~/.claude/projects/*/{session_id}.jsonl")
    hits = glob.glob(pattern)
    return hits[0] if hits else None


def leftover_markers():
    out = subprocess.run(["ps", "-eo", "pid,args"], capture_output=True, text=True).stdout
    # A hook's marker is also in the --settings of the claude it was given to,
    # which is not the hook running.
    return [
        line.strip()
        for line in out.splitlines()
        if "PROBE-" in line and "ps -eo" not in line and "--settings" not in line
    ]


def main():
    if len(sys.argv) < 2 or sys.argv[1] not in PROBES:
        sys.exit(f"usage: {sys.argv[0]} <{'|'.join(PROBES)}> [options]")
    name = sys.argv[1]
    fmt = "stream-json"
    tag = None
    sig = None
    after_result = False
    env = dict(os.environ)
    overrides = []
    extra = []
    for arg in sys.argv[2:]:
        if arg.startswith("--format="):
            fmt = arg.split("=", 1)[1]
        elif arg == "--after-result":
            after_result = True
        elif arg.startswith("--signal="):
            sig = arg.split("=", 1)[1]
        elif arg.startswith("--tag="):
            tag = arg.split("=", 1)[1]
        elif "=" in arg and not arg.startswith("-"):
            key, value = arg.split("=", 1)
            env[key] = value
            overrides.append(arg)
        else:
            extra.append(arg)
    out_dir = os.path.join(REPO, "target", "claude-probes", f"{name}-{tag}" if tag else name)
    os.makedirs(out_dir, exist_ok=True)

    session_id = str(uuid.uuid4())
    args = [
        "claude",
        "--session-id", session_id,
        "--print",
        "--permission-mode", "dontAsk",
        "--output-format", fmt,
    ]
    if fmt == "stream-json":
        args.append("--verbose")
    args += PROBE_ARGS.get(name, []) + extra

    start = time.monotonic()
    proc = subprocess.Popen(
        args,
        cwd=REPO,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=env,
    )
    proc.stdin.write(PROBES[name])
    proc.stdin.close()

    signal_log = []
    first_result = threading.Event()
    if sig:
        threading.Thread(
            target=signal_when_running,
            args=(proc, MARKERS[name], sig, signal_log, first_result if after_result else None),
            daemon=True,
        ).start()

    with open(os.path.join(out_dir, "events.jsonl"), "w") as events:
        for line in proc.stdout:
            events.write(f"{time.monotonic() - start:8.2f} {line}")
            events.flush()
            if '"type":"result"' in line:
                first_result.set()
    stderr = proc.stderr.read()
    code = proc.wait()
    wall = time.monotonic() - start

    with open(os.path.join(out_dir, "stderr.txt"), "w") as f:
        f.write(stderr)

    # Marker processes still running right after claude exited = work it
    # abandoned. Probes run concurrently show up in each other's lists; tell
    # them apart by marker letter.
    at_exit = leftover_markers()

    transcript = find_transcript(session_id)
    if transcript:
        shutil.copy(transcript, os.path.join(out_dir, "transcript.jsonl"))

    summary = [
        f"session_id: {session_id}",
        f"args: {json.dumps(args)}",
        f"env overrides: {overrides}",
        f"signal: {'; '.join(signal_log) or 'none'}",
        f"exit_code: {code}",
        f"wall_secs: {wall:.1f}",
        f"marker processes alive at exit: {at_exit or 'none'}",
        f"transcript: {transcript or 'not found'}",
    ]
    with open(os.path.join(out_dir, "summary.txt"), "w") as f:
        f.write("\n".join(summary) + "\n")
    print("\n".join(summary))


if __name__ == "__main__":
    main()
