#!/usr/bin/env python3
"""One-off probe for bz hrafnar#68: in codex rollouts, how long do turns go
without a progress-bearing line once token_count lines whose token totals did
not change are discounted?

For every rollout under ~/.codex/sessions, walk each turn (task_started to
task_complete / turn_aborted) and record the longest gap between consecutive
"progress" lines, where progress is any line except a token_count whose
total_token_usage equals the previous one seen (or is null). Prints the worst
gaps among turns that completed with task_complete, which are healthy runs by
construction, plus the same gap measured on raw line growth for comparison.
"""
import json
import os
import sys
from datetime import datetime

ROOT = os.path.expanduser("~/.codex/sessions")


def ts(line):
    return datetime.fromisoformat(line["timestamp"].replace("Z", "+00:00"))


def scan(path):
    turns = []
    cur = None
    last_total = None
    with open(path, encoding="utf-8", errors="replace") as fh:
        for raw in fh:
            try:
                line = json.loads(raw)
                t = ts(line)
            except Exception:
                continue
            payload = line.get("payload") or {}
            ptype = payload.get("type")
            if line.get("type") == "event_msg" and ptype == "task_started":
                cur = {"start": t, "last_prog": t, "last_raw": t, "gap": 0.0,
                       "raw_gap": 0.0, "gap_at": None}
                continue
            if cur is None:
                continue
            raw_gap = (t - cur["last_raw"]).total_seconds()
            cur["raw_gap"] = max(cur["raw_gap"], raw_gap)
            cur["last_raw"] = t
            progress = True
            if line.get("type") == "event_msg" and ptype == "token_count":
                info = payload.get("info")
                total = info.get("total_token_usage") if info else None
                if total is None or total == last_total:
                    progress = False
                last_total = total if total is not None else last_total
            if progress:
                gap = (t - cur["last_prog"]).total_seconds()
                if gap > cur["gap"]:
                    cur["gap"] = gap
                    cur["gap_at"] = line["timestamp"]
                cur["last_prog"] = t
            if line.get("type") == "event_msg" and ptype in ("task_complete", "turn_aborted"):
                cur["end"] = ptype
                turns.append(cur)
                cur = None
    return turns


def main():
    limit = int(sys.argv[1]) if len(sys.argv) > 1 else 25
    rows = []
    for dirpath, _, files in os.walk(ROOT):
        for name in files:
            if name.endswith(".jsonl"):
                path = os.path.join(dirpath, name)
                for turn in scan(path):
                    rows.append((turn, path))
    done = [r for r in rows if r[0]["end"] == "task_complete"]
    done.sort(key=lambda r: r[0]["gap"], reverse=True)
    print(f"turns scanned: {len(rows)}, completed: {len(done)}")
    for turn, path in done[:limit]:
        print(f"{turn['gap']:8.0f}s progress gap (raw {turn['raw_gap']:6.0f}s) at {turn['gap_at']}  {path}")


if __name__ == "__main__":
    main()
