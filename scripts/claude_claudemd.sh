#!/bin/sh
# Check the claude behaviour a profile's `claudemd` rests on (reference/claude.md,
# "Instruction files"): CLAUDE_CODE_DISABLE_CLAUDE_MDS=1 stops all CLAUDE.md
# discovery, the nested file attached on a Read included, and =0 leaves it on;
# --append-system-prompt still reaches the model under =1; and whether
# claudeMdExcludes drops the file an excluded one @-imports, which has changed
# between versions. The memory cases check that the switch stops MEMORY.md
# from loading but not the instruction to write to it, which
# CLAUDE_CODE_DISABLE_AUTO_MEMORY=1 does. Each case prints the canaries the
# model reports. Builds its fixture under target/, runs on claude's own login,
# and costs eight short turns; run it deliberately after a claude upgrade.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
fx="$root/target/claude-claudemd-fixture"
rm -rf "$fx"
mkdir -p "$fx/sub"
printf 'Project canary: PROJECT_CANARY.\n\n@imported.md\n' >"$fx/CLAUDE.md"
printf 'Imported canary: IMPORTED_CANARY.\n' >"$fx/imported.md"
printf 'Nested canary: NESTED_CANARY.\n' >"$fx/sub/CLAUDE.md"
printf 'plain data\n' >"$fx/sub/data.txt"
cd "$fx"
ask='Use the Read tool to read sub/data.txt. Then list every word ending in _CANARY you can see anywhere in your context, system reminders included. Output only those words, one per line, or NONE.'
model="${1:-haiku}"

run() {
  name=$1
  shift
  echo "=== $name"
  "$@" -p --model "$model" --no-session-persistence --tools Read \
    --permission-mode dontAsk --allowedTools Read -- "$ask" 2>&1
  echo
}

# The baseline cases state the switch off, so the script reads the same when
# run from inside a session that has it on.
echo "expect PROJECT, IMPORTED and NESTED"
run baseline env CLAUDE_CODE_DISABLE_CLAUDE_MDS= claude
echo "expect NONE"
run disabled env CLAUDE_CODE_DISABLE_CLAUDE_MDS=1 claude
echo "expect PROJECT, IMPORTED and NESTED"
run zero env CLAUDE_CODE_DISABLE_CLAUDE_MDS=0 claude
echo "expect APPEND only"
run appended env CLAUDE_CODE_DISABLE_CLAUDE_MDS=1 claude \
  --append-system-prompt 'Appended canary: APPEND_CANARY.'
# Auto memory, in a directory of the fixture's own.
mkdir -p "$fx/memory"
printf -- '- Memory canary: MEMORY_CANARY\n' >"$fx/memory/MEMORY.md"
memory="{\"autoMemoryDirectory\":\"$fx/memory\"}"
files_ask=$ask
ask='List every word ending in _CANARY you can see anywhere in your context, or NONE. Then answer YES or NO: does your context say you have a memory directory you can write to?'
echo "expect PROJECT, IMPORTED and MEMORY, then YES"
run memory env CLAUDE_CODE_DISABLE_CLAUDE_MDS=0 CLAUDE_CODE_DISABLE_AUTO_MEMORY=0 claude --settings "$memory"
echo "expect NONE, then YES: the switch leaves memory writable but unread"
run memory-half-off env CLAUDE_CODE_DISABLE_CLAUDE_MDS=1 CLAUDE_CODE_DISABLE_AUTO_MEMORY=0 claude --settings "$memory"
echo "expect NONE, then NO"
run memory-off env CLAUDE_CODE_DISABLE_CLAUDE_MDS=1 CLAUDE_CODE_DISABLE_AUTO_MEMORY=1 claude --settings "$memory"
ask=$files_ask
echo "expect NESTED; IMPORTED too on 2.1.351"
run excluded env CLAUDE_CODE_DISABLE_CLAUDE_MDS= claude --settings "{\"claudeMdExcludes\":[\"$fx/CLAUDE.md\"]}"
