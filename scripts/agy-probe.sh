#!/bin/sh
# Probe `agy -p --output-format stream-json` and print stdout, stderr and the
# exit status separately. Re-run after an agy upgrade to re-check the stream
# shape an agy adapter would decode.
#
# usage: scripts/agy-probe.sh [resume <id>] [prompt <text>] [stdin <file>] [agy args...]
# The prompt goes as the -p argument; default "say hi". `stdin <file>` sends
# the file on stdin instead and adds `--input-format stream-json`, one JSON
# message per line, to probe steering. `resume <id>` resumes that
# conversation; agy picks its own ids, so take one from a previous run.
set -u
resume=
prompt='say hi'
stdin_file=
while [ $# -ge 2 ]; do
    case $1 in
        resume) resume=$2; shift 2 ;;
        prompt) prompt=$2; shift 2 ;;
        stdin) stdin_file=$2; shift 2 ;;
        *) break ;;
    esac
done
out_dir=target/agy-probe/$$
mkdir -p "$out_dir"
if [ -n "$resume" ]; then
    set -- --conversation "$resume" "$@"
fi
if [ -n "$stdin_file" ]; then
    agy --input-format stream-json --output-format stream-json -p= "$@" \
        < "$stdin_file" > "$out_dir/stdout" 2> "$out_dir/stderr"
else
    agy -p "$prompt" --output-format stream-json "$@" \
        < /dev/null > "$out_dir/stdout" 2> "$out_dir/stderr"
fi
status=$?
echo "agy: $(agy --version 2>&1)"
echo "exit: $status"
echo "--- stdout"
cat "$out_dir/stdout"
echo "--- stderr"
cat "$out_dir/stderr"
