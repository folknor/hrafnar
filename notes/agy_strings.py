#!/usr/bin/env python3
"""Print the printable bytes around each occurrence of a needle in a binary.

usage: python3 -I notes/agy_strings.py BINARY NEEDLE [before] [after]
One-off helper for reading agy's closed-source binary.
"""

import re
import sys

path, needle = sys.argv[1], sys.argv[2].encode()
before = int(sys.argv[3]) if len(sys.argv) > 3 else 400
after = int(sys.argv[4]) if len(sys.argv) > 4 else 200
data = open(path, "rb").read()
start = 0
while (at := data.find(needle, start)) != -1:
    chunk = data[max(0, at - before):at + len(needle) + after]
    print(f"@{at}:", re.sub(rb"[^\x20-\x7e]+", b" | ", chunk).decode())
    print()
    start = at + 1
