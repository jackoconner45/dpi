#!/usr/bin/env bash
# Prove an extension command's argument completions behave like the original's.
#
#   tools/parity/check-completions.sh
#
# `pi.registerCommand(name, { getArgumentCompletions })` is a documented part of the extension API.
# The original copies that function onto the palette row it builds for the command, so the editor asks
# it while the user types. Two observable consequences are checked here, both against the original:
#
#   1. **The menu.** `/compprobe s` lists the completer's row.
#   2. **The swallowed Enter.** With the menu open and the completion exactly equal to what was typed,
#      the original applies the completion and consumes the keystroke without submitting. A second
#      Enter runs the command. The port used to submit on the first Enter because the completer was
#      dropped at the JS boundary.
#
# A third command (`plainprobe`, no completer) is the control: there the first Enter must submit.
#
# Needs: tmux, node (for the original), the port built, the mock provider on 127.0.0.1:18080.
set -uo pipefail

cd "$(dirname "$0")/../.." || exit 1
PARITY_DIR=${PARITY_DIR:-$HOME/.hermes/cache/scratch/parity}
PI_TS_ENTRY=${PI_TS_ENTRY:-/home/malachi/pi/packages/coding-agent/src/cli.ts}
PI_RS_BIN=${PI_RS_BIN:-$(pwd)/target/debug/dpi}
SOCKET=${PARITY_SOCKET:-parity-completions}
export PARITY_DIR

mkdir -p "$PARITY_DIR"
if ! (exec 3<>/dev/tcp/127.0.0.1/18080) 2>/dev/null; then
  python3 tools/parity/mock_openai.py 18080 > "$PARITY_DIR/mock.log" 2>&1 &
  sleep 1
fi

EXTENSION=$(cat <<'JS'
module.exports = function (api) {
  api.registerCommand("compprobe", {
    description: "completion probe",
    getArgumentCompletions: (prefix) =>
      "status".startsWith(prefix) ? [{ value: "status", label: "Show status" }] : null,
    handler: async (args, ctx) => { ctx.ui.notify("ARGS=[" + args + "]", "info"); },
  });
  api.registerCommand("plainprobe", {
    description: "no completer",
    handler: async (args, ctx) => { ctx.ui.notify("PLAIN=[" + args + "]", "info"); },
  });
};
JS
)

prepare() { # <which>
  local which=$1 dir="$PARITY_DIR/completions-$1"
  rm -rf "$dir"; mkdir -p "$dir/extensions"
  printf '{"providers":{"mock":{"api":"openai-completions","baseUrl":"http://127.0.0.1:18080/v1","apiKey":"mock-key","models":[{"id":"mock-echo-1","contextWindow":128000,"maxTokens":8192}]}}}\n' \
    > "$dir/models.json"
  printf '%s\n' "$EXTENSION" > "$dir/extensions/compprobe.js"
}

start() { # <which> <session>
  local which=$1 session=$2 bin
  if [ "$which" = ts ]; then bin="node $PI_TS_ENTRY"; else bin=$PI_RS_BIN; fi
  prepare "$which"
  tmux -L "$SOCKET" kill-session -t "$session" 2>/dev/null
  tmux -L "$SOCKET" new-session -d -s "$session" -x 100 -y 30 \
    "cd $PARITY_DIR/work && PI_CODING_AGENT_DIR=$PARITY_DIR/completions-$which DPI_CODING_AGENT_DIR=$PARITY_DIR/completions-$which TERM=xterm-256color $bin \
       --offline --model mock/mock-echo-1 --no-mcp --no-skills --no-prompt-templates \
       --no-context-files --no-session"
  sleep "${PARITY_STARTUP:-6}"
}

capture() { # <session> <file>
  tmux -L "$SOCKET" capture-pane -p -t "$1" > "$2"
}

status=0
compare() { # <label> <a> <b>
  if diff -q <(tools/parity/normalize-brand.sh < "$2") <(tools/parity/normalize-brand.sh < "$3") > /dev/null 2>&1; then
    echo "$1: IDENTICAL"
  else
    echo "$1: DIFF"
    diff <(tools/parity/normalize-brand.sh < "$2") <(tools/parity/normalize-brand.sh < "$3") | head -12
    status=1
  fi
}

run() { # <which>
  local which=$1 session="completions-$1"
  start "$which" "$session"
  tmux -L "$SOCKET" send-keys -l -t "$session" "/compprobe s"
  sleep 2
  capture "$session" "$PARITY_DIR/completions-$which-menu.txt"
  tmux -L "$SOCKET" send-keys -t "$session" Enter
  sleep 2
  capture "$session" "$PARITY_DIR/completions-$which-swallow.txt"
  # The second Enter runs the command; the notify lands above the editor.
  tmux -L "$SOCKET" send-keys -t "$session" Enter
  sleep 2
  capture "$session" "$PARITY_DIR/completions-$which-run.txt"
  # Clear the buffer and try the control command, whose first Enter must submit.
  tmux -L "$SOCKET" send-keys -t "$session" C-u
  sleep 0.5
  tmux -L "$SOCKET" send-keys -l -t "$session" "/plainprobe hi"
  sleep 1
  tmux -L "$SOCKET" send-keys -t "$session" Enter
  sleep 2
  capture "$session" "$PARITY_DIR/completions-$which-control.txt"
  tmux -L "$SOCKET" kill-session -t "$session" 2>/dev/null
}

run ts
run rs

compare "completion menu" "$PARITY_DIR/completions-ts-menu.txt" "$PARITY_DIR/completions-rs-menu.txt"
compare "exact-match swallow" "$PARITY_DIR/completions-ts-swallow.txt" "$PARITY_DIR/completions-rs-swallow.txt"
compare "second Enter runs" "$PARITY_DIR/completions-ts-run.txt" "$PARITY_DIR/completions-rs-run.txt"
compare "no completer submits" "$PARITY_DIR/completions-ts-control.txt" "$PARITY_DIR/completions-rs-control.txt"
exit $status
