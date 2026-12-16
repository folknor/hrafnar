#!/usr/bin/env bash
# Run `hrafnar list --all` in every sibling project that has a .hrafnar.toml
# or .review.toml, to check that existing files still parse under the
# current resolver.
#
# Usage: notes/config_sweep.sh [hrafnar-binary]
# Defaults to the release build under ./target.
set -u
here="$(cd "$(dirname "$0")/.." && pwd)"
bin="${1:-$here/target/release/hrafnar}"
failed=0
for cfg in "$here"/../*/.hrafnar.toml "$here"/../*/.review.toml; do
    [ -e "$cfg" ] || continue
    dir="$(dirname "$cfg")"
    name="$(basename "$dir")"
    if out="$(cd "$dir" && "$bin" list --all 2>&1)"; then
        echo "ok      $name"
    else
        echo "FAILED  $name"
        echo "$out" | sed 's/^/        /'
        failed=1
    fi
done
exit "$failed"
