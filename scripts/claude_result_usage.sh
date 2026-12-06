#!/bin/sh
# Print the `result` event of one minimal `claude -p` stream-json turn, for
# re-checking the usage fields hrafnar reads from it (reference/claude.md,
# "Usage and cost"): result_index, and model_usage_since_last_result with its
# token counters, TTL split, costUSD and costBasis. One fresh turn only: it
# cannot show resume or multi-result behaviour. Costs one short turn; run it
# deliberately after a claude upgrade.
set -eu
printf 'Reply with the single word ok.' |
  claude -p --output-format stream-json --verbose --model "${1:-sonnet}" |
  grep '"type":"result"'
