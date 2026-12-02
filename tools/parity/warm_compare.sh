#!/usr/bin/env bash
# Compare what the two binaries do when cache warming can actually fire.
#
#   tools/parity/warm_compare.sh
#
# The mock model used everywhere else has no prices and no prompt-cache lifetime, so `evaluateCacheWarming`
# always declines and the refresh path never runs - both binaries just report "cache lifetime unavailable".
# This scenario adds a second model that carries prices and a short cache lifetime, which is enough for the
# policy to accept, and then compares the `/session` block (status and cost) as well as the `usage` entries
# the session file records.
set -u

PARITY_DIR=${PARITY_DIR:-$HOME/.hermes/cache/scratch/parity}
PI_TS_ENTRY=${PI_TS_ENTRY:-/home/malachi/pi/packages/coding-agent/src/cli.ts}
PI_RS_BIN=${PI_RS_BIN:-$(cd "$(dirname "$0")/../.." && pwd)/target/debug/dpi}
SOCKET=${PARITY_SOCKET:-parity-warm}

models() {
  local dir=$1
  mkdir -p "$dir"
  cat > "$dir/models.json" <<'JSON'
{"providers":{"mock":{"api":"openai-completions","baseUrl":"http://127.0.0.1:18080/v1","apiKey":"mock-key","models":[
  {"id":"mock-echo-1","contextWindow":128000,"maxTokens":8192},
  {"id":"mock-cached-1","name":"Mock Cached","contextWindow":128000,"maxTokens":8192,
   "cost":{"input":3,"output":15,"cacheRead":0.3,"cacheWrite":3.75},
   "promptCache":{"short":12,"long":3600}}
]}}}
JSON
}

run() {
  local which=$1 bin=$2
  local dir=$PARITY_DIR/warm-$which
  rm -rf "$dir"; models "$dir" "$which"
  mkdir -p "$PARITY_DIR/work"
  local s=warm-$which
  tmux -L "$SOCKET" kill-session -t "$s" 2>/dev/null
  tmux -L "$SOCKET" new-session -d -s "$s" -x 110 -y 36 \
    "cd $PARITY_DIR/work && PI_CODING_AGENT_DIR=$dir DPI_CODING_AGENT_DIR=$dir TERM=xterm-256color $bin --offline --model mock/mock-cached-1 \
     --no-extensions --no-mcp --no-skills --no-prompt-templates --no-context-files"
  sleep 8
  tmux -L "$SOCKET" send-keys -l -t "$s" "hi"
  sleep 1
  tmux -L "$SOCKET" send-keys -t "$s" Enter
  # Long enough for the run to settle and for the idle policy to decide; the refresh itself is a
  # request the mock answers immediately.
  sleep 20
  tmux -L "$SOCKET" send-keys -l -t "$s" "/session"
  sleep 1
  tmux -L "$SOCKET" send-keys -t "$s" Enter
  sleep 4
  tmux -L "$SOCKET" send-keys -t "$s" End
  sleep 1
  tmux -L "$SOCKET" capture-pane -p -t "$s" > "$PARITY_DIR/warm-$which.txt"
  tmux -L "$SOCKET" kill-session -t "$s" 2>/dev/null
  # The usage entries the warmer appends, one per refresh.
  grep -ho '"kind":"cache_warm"' "$dir"/sessions/*/*.jsonl 2>/dev/null | wc -l > "$PARITY_DIR/warm-$which-refreshes.txt"
}

run ts "node $PI_TS_ENTRY"
run rs "$PI_RS_BIN"

status=0
if diff -q "$PARITY_DIR/warm-ts-refreshes.txt" "$PARITY_DIR/warm-rs-refreshes.txt" > /dev/null 2>&1; then
  echo "warm refreshes: IDENTICAL ($(cat "$PARITY_DIR/warm-rs-refreshes.txt"))"
else
  echo "warm refreshes: DIFF ($(cat "$PARITY_DIR/warm-ts-refreshes.txt") vs $(cat "$PARITY_DIR/warm-rs-refreshes.txt"))"
  status=1
fi

normalise() {
  sed 's/\x1b\[[0-9;]*[A-Za-z]//g' "$1" \
    | sed -E -e 's/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/<id>/g' \
             -e 's#warm-(ts|rs)/#warm-#g' \
             -e 's/[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9-]+Z/<ts>/g'
}

if diff -q <(normalise "$PARITY_DIR/warm-ts.txt") <(normalise "$PARITY_DIR/warm-rs.txt") > /dev/null 2>&1; then
  echo "warm session block: IDENTICAL"
else
  echo "warm session block: DIFF"
  diff <(normalise "$PARITY_DIR/warm-ts.txt") <(normalise "$PARITY_DIR/warm-rs.txt") | head -16
  status=1
fi
exit $status
