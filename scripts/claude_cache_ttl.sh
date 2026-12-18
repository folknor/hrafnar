#!/bin/sh
# Check that claude honours CLAUDE_CODE_PROMPT_CACHE_TTL, the variable hrafnar
# sets for a profile's `prompt_cache_ttl` (reference/claude.md, "Prompt cache
# TTL"): one minimal `claude -p` turn per case, printing the cache-write split
# of its result. A 5m turn should write ephemeral_5m, a 1h turn ephemeral_1h;
# FORCE_PROMPT_CACHING_5M=1 turns 1h into 5m, and =0 does not.
# A random nonce keeps an earlier cache from absorbing the write. Costs four
# short turns; run it deliberately after a claude upgrade.
set -eu
for case in 5m: 1h: 1h:1 1h:0; do
  ttl=${case%%:*}
  force=${case#*:}
  nonce=$(od -An -N8 -tx8 /dev/urandom | tr -d ' ')
  printf '%s force=%s: ' "$ttl" "$force"
  printf 'Nonce %s. Reply with the single word ok.' "$nonce" |
    CLAUDE_CODE_PROMPT_CACHE_TTL="$ttl" FORCE_PROMPT_CACHING_5M="$force" \
      claude -p --output-format stream-json --verbose --model "${1:-sonnet}" |
    grep '"type":"result"' |
    grep -o '"cache_creation":{[^}]*}'
done
