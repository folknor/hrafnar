#!/usr/bin/env python3
"""Print printable bytes around the first matches in agy's binary."""

import argparse
from pathlib import Path
import re
import sys

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("binary", type=Path)
parser.add_argument("needle")
parser.add_argument("before", nargs="?", type=int, default=400)
parser.add_argument("after", nargs="?", type=int, default=200)
parser.add_argument("--max-hits", type=int, default=50,
                    help="maximum matches to print (default: %(default)s)")
args = parser.parse_args()
if not args.needle:
    parser.error("needle must not be empty")
if args.before < 0 or args.after < 0:
    parser.error("context widths must be nonnegative")
if args.max_hits < 1:
    parser.error("--max-hits must be positive")

needle = args.needle.encode()
data = args.binary.read_bytes()
start = 0
for _ in range(args.max_hits):
    at = data.find(needle, start)
    if at == -1:
        break
    chunk = data[max(0, at - args.before):at + len(needle) + args.after]
    print(f"@{at}:", re.sub(rb"[^\x20-\x7e]+", b" | ", chunk).decode())
    print()
    start = at + 1
else:
    if data.find(needle, start) != -1:
        print(f"More matches omitted after {args.max_hits} hits.", file=sys.stderr)
