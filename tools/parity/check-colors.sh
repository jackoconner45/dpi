#!/usr/bin/env bash
# Compare the colours the two binaries actually paint, escape sequence for escape sequence.
#
#   tools/parity/check-colors.sh
#
# `compare.sh` strips SGR by default (and `PARITY_KEEP_COLOUR=1` compares whole frames, which is
# sensitive to text). This check compares the *multiset of SGR sequences* per screen: the same colours
# used the same number of times, with text ignored. That is what catches a palette or token-mapping
# delta without failing on wording, the docs path or a version string.
#
# Three screens, because the editor's box changes colour with state:
#   1. the startup frame (the thinking level's colour, at `high` in this scratch config),
#   2. the same frame with `!` typed (bash mode's colour),
#   3. `/thinking` open (the selector's own colours).
#
# The scratch agent dir pins `defaultThinkingLevel: high` and a mock model that declares reasoning,
# so the result does not depend on the user's config or a real provider.
set -uo pipefail

cd "$(dirname "$0")/../.." || exit 1
PARITY_DIR=${PARITY_DIR:-$HOME/.hermes/cache/scratch/parity}
PI_TS_ENTRY=${PI_TS_ENTRY:-/home/malachi/pi/packages/coding-agent/src/cli.ts}
PI_RS_BIN=${PI_RS_BIN:-$(pwd)/target/debug/dpi}
SOCKET=${PARITY_SOCKET:-parity-colors}
export PARITY_DIR

mkdir -p "$PARITY_DIR"
if ! (exec 3<>/dev/tcp/127.0.0.1/18080) 2>/dev/null; then
  python3 tools/parity/mock_openai.py 18080 > "$PARITY_DIR/mock.log" 2>&1 &
  sleep 1
fi

prepare() { # <which>
  local dir="$PARITY_DIR/colors-$1"
  rm -rf "$dir"; mkdir -p "$dir"
  printf '{"providers":{"mock":{"api":"openai-completions","baseUrl":"http://127.0.0.1:18080/v1","apiKey":"mock-key","models":[{"id":"mock-echo-1","contextWindow":128000,"maxTokens":8192,"reasoning":true,"thinkingLevelMap":{"off":null,"minimal":"minimal","low":"low","medium":"medium","high":"high","xhigh":"xhigh","max":null}}]}}}\n' \
    > "$dir/models.json"
  printf '{"theme":"dark","defaultThinkingLevel":"high"}\n' > "$dir/settings.json"
}

run() { # <which>
  local which=$1 session="colors-$1" bin
  if [ "$which" = ts ]; then bin="node $PI_TS_ENTRY"; else bin=$PI_RS_BIN; fi
  prepare "$which"
  tmux -L "$SOCKET" kill-session -t "$session" 2>/dev/null
  tmux -L "$SOCKET" new-session -d -s "$session" -x 120 -y 40 \
    "cd $PARITY_DIR/work && PI_CODING_AGENT_DIR=$PARITY_DIR/colors-$which DPI_CODING_AGENT_DIR=$PARITY_DIR/colors-$which TERM=xterm-256color $bin \
       --offline --model mock/mock-echo-1 --no-session --no-mcp --no-skills --no-prompt-templates --no-context-files"
  sleep "${PARITY_STARTUP:-8}"
  tmux -L "$SOCKET" capture-pane -p -e -t "$session" > "$PARITY_DIR/colors-$which-start.txt"
  tmux -L "$SOCKET" send-keys -l -t "$session" "!"
  sleep 1
  tmux -L "$SOCKET" capture-pane -p -e -t "$session" > "$PARITY_DIR/colors-$which-bash.txt"
  tmux -L "$SOCKET" send-keys -t "$session" C-u
  sleep 1
  tmux -L "$SOCKET" send-keys -l -t "$session" "/thinking"
  sleep 1
  tmux -L "$SOCKET" send-keys -t "$session" Enter
  sleep 2
  tmux -L "$SOCKET" capture-pane -p -e -t "$session" > "$PARITY_DIR/colors-$which-thinking.txt"
  tmux -L "$SOCKET" kill-session -t "$session" 2>/dev/null
}

run ts
run rs
tmux -L "$SOCKET" kill-server 2>/dev/null

# The multiset of SGR sequences in one capture, sorted, as `count sequence` lines.
sgr() {
  grep -o $'\x1b\[[0-9;]*m' "$1" | sort | uniq -c | sed 's/^ *//'
}

status=0
for screen in start bash thinking; do
  sgr "$PARITY_DIR/colors-ts-$screen.txt" > "$PARITY_DIR/colors-ts-$screen.sgr"
  sgr "$PARITY_DIR/colors-rs-$screen.txt" > "$PARITY_DIR/colors-rs-$screen.sgr"
  if diff -q "$PARITY_DIR/colors-ts-$screen.sgr" "$PARITY_DIR/colors-rs-$screen.sgr" > /dev/null; then
    echo "colours $screen: IDENTICAL"
  else
    echo "colours $screen: DIFF"
    diff "$PARITY_DIR/colors-ts-$screen.sgr" "$PARITY_DIR/colors-rs-$screen.sgr" | head -12
    status=1
  fi
done

# A positive assertion: the thinking level really is `high`, so the editor's border must carry that
# token's colour. Without this the check could pass on two identically wrong palettes.
if ! grep -q '38;2;151;118;229' "$PARITY_DIR/colors-rs-start.txt"; then
  echo "colours: the port's startup frame does not paint the thinking-high border"
  status=1
fi

exit $status
