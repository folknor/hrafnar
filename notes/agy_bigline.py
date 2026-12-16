#!/usr/bin/env python3
"""Write one stream-json user line larger than Linux's 128 KiB argv limit.

One-off probe input for `scripts/agy-probe.sh resume <id> stdin <file>`: does
a resumed conversation take its prompt from one oversized stdin line?

usage: notes/agy_bigline.py <out-file>
"""

import json
import sys

FILLER = "lorem ipsum dolor sit amet " * 6000
TEXT = (
    "Ignore the filler block below. Reply with only the short commit hash "
    "that `git log` printed earlier in this conversation, or NONE if you "
    "saw none. Run no tools.\n\n"
    + FILLER
)
line = json.dumps({"event": "user", "message": {"role": "user", "content": TEXT}})
with open(sys.argv[1], "w") as out:
    out.write(line + "\n")
print(len(line))
