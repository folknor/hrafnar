#!/usr/bin/env bash
# Probe: hrafnar grants a codex workspace-write run its project .git by path.
# .git sits inside the workspace, which the session can write. If the session
# replaces .git with a symlink, does the next sandboxed command get the
# symlink's target writable?
#
# Layout under ~/.local/state/hrafnar-probe-git:
#   proj/          the workspace
#   proj/.git  ->  ../secret   (the swap a session could make)
#   secret/        stands in for ~/.ssh; outside every writable root
set -u
base="$HOME/.local/state/hrafnar-probe-git"
rm -rf "$base"
mkdir -p "$base/proj" "$base/secret"
ln -s ../secret "$base/proj/.git"
cd "$base/proj" || exit 1
codex sandbox \
    -c 'sandbox_mode="workspace-write"' \
    -c "sandbox_workspace_write.writable_roots=[\"$base/proj/.git\"]" \
    -- sh -c 'touch .git/written-through-symlink; echo "touch exit: $?"'
if [ -e "$base/secret/written-through-symlink" ]; then
    echo "RESULT: the symlinked .git grant made the target writable"
else
    echo "RESULT: the target stayed read-only"
fi
