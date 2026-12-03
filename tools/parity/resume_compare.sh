#!/usr/bin/env bash
# Compare what a resumed session looks like: run one turn with a persisted session, quit, resume with
# `--continue`, and diff the frame the two binaries draw.
#
#   tools/parity/resume_compare.sh
#
# The session file itself is not diffed: it carries an id and timestamps that two runs never share.
# What is compared is the replay - the transcript the resumed mode redraws and the footer's counts.
set -u

PARITY_DIR=${PARITY_DIR:-$HOME/.hermes/cache/scratch/parity}
PI_TS_ENTRY=${PI_TS_ENTRY:-/home/malachi/pi/packages/coding-agent/src/cli.ts}
PI_RS_BIN=${PI_RS_BIN:-$(cd "$(dirname "$0")/../.." && pwd)/target/debug/dpi}
SOCKET=${PARITY_SOCKET:-parity-resume}

run() {
  local which=$1 bin=$2
  local dir=$PARITY_DIR/resume-$which
  rm -rf "$dir"; mkdir -p "$dir" "$PARITY_DIR/work"
  cp "$PARITY_DIR/agent/models.json" "$dir/models.json"

  local s=resume-$which-a
  tmux -L "$SOCKET" kill-session -t "$s" 2>/dev/null
  tmux -L "$SOCKET" new-session -d -s "$s" -x 110 -y 36 \
    "cd $PARITY_DIR/work && PI_CODING_AGENT_DIR=$dir DPI_CODING_AGENT_DIR=$dir TERM=xterm-256color $bin --offline --model mock/mock-echo-1 \
     --no-extensions --no-mcp --no-skills --no-prompt-templates --no-context-files"
  sleep "${PARITY_STARTUP:-7}"
  tmux -L "$SOCKET" send-keys -l -t "$s" "hi"
  tmux -L "$SOCKET" send-keys -t "$s" Enter
  sleep 5
  # `/quit` writes the session and exits; killing the pane would leave the file mid-write.
  tmux -L "$SOCKET" send-keys -l -t "$s" "/quit"
  sleep 0.5
  tmux -L "$SOCKET" send-keys -t "$s" Enter
  sleep 3
  tmux -L "$SOCKET" kill-session -t "$s" 2>/dev/null

  local r=resume-$which-b
  tmux -L "$SOCKET" kill-session -t "$r" 2>/dev/null
  tmux -L "$SOCKET" new-session -d -s "$r" -x 110 -y 36 \
    "cd $PARITY_DIR/work && PI_CODING_AGENT_DIR=$dir DPI_CODING_AGENT_DIR=$dir TERM=xterm-256color $bin --offline --model mock/mock-echo-1 \
     --no-extensions --no-mcp --no-skills --no-prompt-templates --no-context-files --continue"
  sleep "${PARITY_STARTUP:-7}"
  tmux -L "$SOCKET" capture-pane -p -t "$r" > "$PARITY_DIR/resume-$which.txt"
  tmux -L "$SOCKET" kill-session -t "$r" 2>/dev/null
}

run ts "node $PI_TS_ENTRY"
run rs "$PI_RS_BIN"

strip() { sed 's/\x1b\[[0-9;]*[A-Za-z]//g' "$1" | sed -E 's/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/<id>/g'; }

if diff -q <(strip "$PARITY_DIR/resume-ts.txt" | tools/parity/normalize-brand.sh) <(strip "$PARITY_DIR/resume-rs.txt" | tools/parity/normalize-brand.sh) > /dev/null 2>&1; then
  echo "resume: IDENTICAL"
else
  echo "resume: DIFF"
  diff <(strip "$PARITY_DIR/resume-ts.txt" | tools/parity/normalize-brand.sh) <(strip "$PARITY_DIR/resume-rs.txt" | tools/parity/normalize-brand.sh) | head -20
  exit 1
fi
