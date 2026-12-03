#!/usr/bin/env bash
# Compare the session-backed extension API members between the original and the port.
#
#   tools/parity/check-api-members.sh
#
# Loads tools/parity/extensions/apiprobe.js into both binaries, runs its `/apiprobe` command, and
# diffs the captured pane. The probe reports what each member answered, so the comparison is on
# observable behaviour - including whether a member threw.
#
# Needs: tmux, node (for the original), the port built, the parity mock provider (started here if
# absent). PARITY_DIR must be writable and must not be the system temp dir.
set -uo pipefail

cd "$(dirname "$0")/../.." || exit 1
PARITY_DIR=${PARITY_DIR:-$HOME/.hermes/cache/scratch/parity}
# The extension under test and the command it registers, so the same harness drives the API-member
# probe and the custom-footer probe.
EXT=${EXT:-apiprobe.js}
CMD=${CMD:-/apiprobe}
PARITY_SOCKET=${PARITY_SOCKET:-parity}
PI_TS_ENTRY=${PI_TS_ENTRY:-/home/malachi/pi/packages/coding-agent/src/cli.ts}
PI_RS_BIN=${PI_RS_BIN:-$(pwd)/target/debug/dpi}
export PARITY_DIR PARITY_SOCKET

mkdir -p "$PARITY_DIR/work" "$PARITY_DIR/agent"
printf '{"providers":{"mock":{"api":"openai-completions","baseUrl":"http://127.0.0.1:18080/v1","apiKey":"mock-key","models":[{"id":"mock-echo-1","contextWindow":128000,"maxTokens":8192}]}}}' \
  > "$PARITY_DIR/agent/models.json"
if ! (exec 3<>/dev/tcp/127.0.0.1/18080) 2>/dev/null; then
  python3 tools/parity/mock_openai.py 18080 > "$PARITY_DIR/mock.log" 2>&1 &
  sleep 1
fi

prepare() { # <which>
  local dir=$PARITY_DIR/api-$1
  rm -rf "$dir"; mkdir -p "$dir/extensions"
  cp "$PARITY_DIR/agent/models.json" "$dir/models.json"
  cp "tools/parity/extensions/$EXT" "$dir/extensions/"
}

run_probe() { # <which>
  local which=$1
  local dir=$PARITY_DIR/api-$which
  local socket=$PARITY_SOCKET
  local session=api-$which
  local bin
  if [ "$which" = ts ]; then bin="node $PI_TS_ENTRY"; else bin=$PI_RS_BIN; fi
  tmux -L "$socket" kill-session -t "$session" 2>/dev/null
  tmux -L "$socket" new-session -d -s "$session" -x 110 -y 40 \
    "cd $PARITY_DIR/work && PI_CODING_AGENT_DIR=$dir DPI_CODING_AGENT_DIR=$dir TERM=xterm-256color $bin --offline \
     --model mock/mock-echo-1 --no-mcp --no-skills --no-prompt-templates --no-context-files --no-session"
  sleep "${PARITY_STARTUP:-10}"
  # An empty command captures the startup frame instead: an extension that installs its component
  # from `session_start` is drawn without any keystroke, which is the state a user sees first.
  if [ -n "$CMD" ]; then
    tmux -L "$socket" send-keys -l -t "$session" "$CMD"; sleep 0.6
    tmux -L "$socket" send-keys -t "$session" Enter; sleep "${PARITY_TURN:-8}"
  else
    sleep "${PARITY_TURN:-8}"
  fi
  # Optional keystrokes for a custom editor: typed literally, one character at a time, exactly as a
  # user would.
  if [ -n "${TYPE:-}" ]; then
    tmux -L "$socket" send-keys -l -t "$session" "$TYPE"; sleep 1.5
  fi
  tmux -L "$socket" capture-pane -p -t "$session" > "$PARITY_DIR/api-$which.txt"
  tmux -L "$socket" kill-session -t "$session" 2>/dev/null
}

prepare ts; prepare rs
run_probe ts
run_probe rs

strip() {
  sed -e 's/\x1b\[[0-9;]*[A-Za-z]//g' \
      -e 's/[0-9a-f]\{8\}-[0-9a-f]\{4\}-[0-9a-f]\{4\}-[0-9a-f]\{4\}-[0-9a-f]\{12\}/<id>/g' "$1"
}

if diff <(strip "$PARITY_DIR/api-ts.txt" | tools/parity/normalize-brand.sh) <(strip "$PARITY_DIR/api-rs.txt" | tools/parity/normalize-brand.sh); then
  echo "api members: IDENTICAL"
else
  echo "api members: DIFF (left: original, right: port)"
  exit 1
fi
