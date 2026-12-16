#!/bin/sh
# One-off probe of agy's permission modes against a throwaway git repository
# under target/agy-perm/ws. Records argv, stdout, stderr and exit per run.
#
# usage: notes/agy_perm_probe.sh <name> <prompt> [agy args...]
set -u
name=$1
prompt=$2
shift 2
top=$(pwd)
ws=$top/target/agy-perm/ws
out=$top/target/agy-perm/$name
mkdir -p "$out"
if [ ! -d "$ws/.git" ]; then
    mkdir -p "$ws"
    git -C "$ws" init -q
    echo hello > "$ws/tracked.txt"
    git -C "$ws" add tracked.txt
    git -C "$ws" -c user.name=p -c user.email=p@p commit -qm init
fi
echo "$@" > "$out/argv"
cd "$ws" || exit 1
agy -p "$prompt" --output-format stream-json --model gemini-4-neon-low "$@" \
    < /dev/null > "$out/stdout" 2> "$out/stderr"
echo "exit: $?"
grep -o '"permission_mode":"[^"]*"' "$out/stdout"
grep -o '"denied_actions":[^]]*]' "$out/stdout"
grep -o '"response":"[^"]*"' "$out/stdout"
cat "$out/stderr"
ls -la "$ws" "$top/target/agy-perm"
git -C "$ws" log --oneline
