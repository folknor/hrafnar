#!/usr/bin/env bash
# One-off probe for hrafnar#18: what must be writable for a codex exec run
# inside a codex workspace-write sandbox to start and persist its session?
#
# Usage: notes/probe_nested_codex.sh [extra writable root ...]
# Each argument is added to sandbox_workspace_write.writable_roots. The inner
# run costs one cheap model turn. Afterwards, check whether its rollout landed
# under ~/.codex/sessions.
set -u

roots=""
for r in "$@"; do
    roots="${roots}\"${r}\","
done
roots="[${roots%,}]"

cd "$(dirname "$0")/.." || exit 1
echo "writable roots: ${roots}"
echo 'Reply with exactly the words: inner ok' |
    codex sandbox \
        -c 'sandbox_mode="workspace-write"' \
        -c "sandbox_workspace_write.writable_roots=${roots}" \
        -- codex exec --skip-git-repo-check --ignore-user-config --ignore-rules \
        -c 'approval_policy="never"' --sandbox read-only -
echo "exit: $?"
