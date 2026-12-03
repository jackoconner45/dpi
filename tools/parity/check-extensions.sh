#!/usr/bin/env bash
# Prove the JavaScript extension runtime dispatches what the original dispatches.
#
#   tools/parity/check-extensions.sh              # hook/factory/command parity, via the probe extension
#   tools/parity/check-extensions.sh --installed  # tool list + system prompt, with your own extensions
#
# The first mode loads tools/parity/extensions/hookprobe.js into a scratch agent directory, runs one
# tool-call turn (the mock answers `TOOLCALL` with a `read` call) and one registered command, and
# compares the two hook logs line for line.
#
# The second mode copies $EXT_DIR (default ~/.pi/agent/extensions) into a scratch agent directory and
# compares the tool list and the system prompt the two binaries send to the provider for one turn.
# That mode does not execute the extensions; it proves they load, register and render.
#
# Needs: tmux, node (for the original), the port built, the mock provider (started here if absent).
set -uo pipefail

cd "$(dirname "$0")/../.." || exit 1
PARITY_DIR=${PARITY_DIR:-$HOME/.hermes/cache/scratch/parity}
PARITY_SOCKET=${PARITY_SOCKET:-parity}
PI_TS_ENTRY=${PI_TS_ENTRY:-/home/malachi/pi/packages/coding-agent/src/cli.ts}
PI_RS_BIN=${PI_RS_BIN:-$(pwd)/target/debug/dpi}
EXT_DIR=${EXT_DIR:-$HOME/.pi/agent/extensions}
# Where the mock records request bodies: the same file this script reads back below.
export PARITY_LOG=${PARITY_LOG:-$PARITY_DIR/requests.jsonl}
export PARITY_DIR PARITY_SOCKET

MODE=hooks
[ "${1:-}" = "--installed" ] && MODE=installed
[ "${1:-}" = "--render" ] && MODE=render
# The installed check runs its own provider on its own port, so a mock someone else started (with a
# different PARITY_LOG) cannot decide whether this check passes.
INSTALLED_PORT=${PARITY_INSTALLED_PORT:-18081}

mkdir -p "$PARITY_DIR/work" "$PARITY_DIR/agent"
printf '{"providers":{"mock":{"api":"openai-completions","baseUrl":"http://127.0.0.1:18080/v1","apiKey":"mock-key","models":[{"id":"mock-echo-1","contextWindow":128000,"maxTokens":8192}]}}}' \
  > "$PARITY_DIR/agent/models.json"
if ! (exec 3<>/dev/tcp/127.0.0.1/18080) 2>/dev/null; then
  python3 tools/parity/mock_openai.py 18080 > "$PARITY_DIR/mock.log" 2>&1 &
  sleep 1
fi
if [ "$MODE" = installed ]; then
  printf '{"providers":{"mock":{"api":"openai-completions","baseUrl":"http://127.0.0.1:%s/v1","apiKey":"mock-key","models":[{"id":"mock-echo-1","contextWindow":128000,"maxTokens":8192}]}}}' \
    "$INSTALLED_PORT" > "$PARITY_DIR/agent/models-installed.json"
  if ! (exec 3<>/dev/tcp/127.0.0.1/"$INSTALLED_PORT") 2>/dev/null; then
    python3 tools/parity/mock_openai.py "$INSTALLED_PORT" > "$PARITY_DIR/mock-installed.log" 2>&1 &
    INSTALLED_MOCK=$!
    trap 'kill "$INSTALLED_MOCK" 2>/dev/null' EXIT
    sleep 1
  fi
fi

prepare() { # <which> <extra flags...>
  local which=$1; shift
  local dir=$PARITY_DIR/ext-$which
  rm -rf "$dir"; mkdir -p "$dir/extensions"
  if [ "$MODE" = installed ]; then
    cp "$PARITY_DIR/agent/models-installed.json" "$dir/models.json"
  else
    cp "$PARITY_DIR/agent/models.json" "$dir/models.json"
  fi
  if [ "$MODE" = installed ]; then
    cp -r "$EXT_DIR/." "$dir/extensions/"
  elif [ "$MODE" = render ]; then
    cp tools/parity/extensions/renderprobe.js "$dir/extensions/"
  else
    cp tools/parity/extensions/hookprobe.js "$dir/extensions/"
  fi
  # The original resolves Pi's specifiers; dpi resolves its own and deliberately not Pi's, so the
  # port's copy of every extension is rewritten to `@dpi/*`. A probe that imports `@earendil-works/
  # pi-*` therefore still exercises the same code on both sides.
  if [ "$which" = rs ]; then
    while IFS= read -r -d '' file; do
      sed -i -e 's#@earendil-works/pi-#@dpi/#g' -e 's#@mariozechner/pi-#@dpi/#g' "$file"
    done < <(find "$dir/extensions" -type f \( -name '*.js' -o -name '*.ts' -o -name '*.mjs' \) -print0)
  fi
}

run_turn() { # <which> <prompt> [command]
  local which=$1 prompt=$2 command=${3:-}
  local dir=$PARITY_DIR/ext-$which
  local socket=$PARITY_SOCKET
  local session=ext-$which
  local bin
  if [ "$which" = ts ]; then bin="node $PI_TS_ENTRY"; else bin=$PI_RS_BIN; fi
  tmux -L "$socket" kill-session -t "$session" 2>/dev/null
  HOOK_LOG=$PARITY_DIR/hook-$which.log
  : > "$HOOK_LOG"
  tmux -L "$socket" new-session -d -s "$session" -x 110 -y 40 \
    "cd $PARITY_DIR/work && PI_CODING_AGENT_DIR=$dir DPI_CODING_AGENT_DIR=$dir HOOK_LOG=$HOOK_LOG TERM=xterm-256color $bin --offline \
     --model mock/mock-echo-1 --no-mcp --no-skills --no-prompt-templates --no-context-files --no-session"
  sleep "${PARITY_STARTUP:-8}"
  tmux -L "$socket" send-keys -l -t "$session" "$prompt"; sleep 0.6
  tmux -L "$socket" send-keys -t "$session" Enter; sleep "${PARITY_TURN:-12}"
  if [ -n "$command" ]; then
    tmux -L "$socket" send-keys -l -t "$session" "$command"; sleep 0.6
    tmux -L "$socket" send-keys -t "$session" Enter; sleep 3
  fi
  # Capture once the frame has stopped changing, as probe.sh does: a fixed sleep captures a
  # mid-start or mid-stream pane under load, which reads as a diff the port did not cause.
  local previous="" current="" out="$PARITY_DIR/ext-$which.txt"
  for _ in $(seq 1 60); do
    current=$(tmux -L "$socket" capture-pane -p -t "$session" 2>/dev/null)
    if [ -n "$previous" ] && [ "$current" = "$previous" ]; then
      printf '%s\n' "$current" > "$out"
      break
    fi
    previous=$current
    sleep 0.5
  done
  if [ ! -s "$out" ]; then printf '%s\n' "$current" > "$out"; fi
  tmux -L "$socket" kill-session -t "$session" 2>/dev/null
}

prepare ts; prepare rs

if [ "$MODE" = installed ]; then
  : > "$PARITY_DIR/requests.jsonl"
  for which in ts rs; do
    if [ "$which" = ts ]; then bin="node $PI_TS_ENTRY"; else bin=$PI_RS_BIN; fi
    # `$bin` is a command line ("node <entry>"), so it must word-split here: quoting it would look
    # for a binary literally named "node /path/cli.ts".
    (cd "$PARITY_DIR/work" && PI_CODING_AGENT_DIR=$PARITY_DIR/ext-$which DPI_CODING_AGENT_DIR=$PARITY_DIR/ext-$which $bin --offline \
      --model mock/mock-echo-1 --no-mcp --no-skills --no-prompt-templates --no-context-files \
      --no-session --print "hi" > /dev/null 2>&1)
  done
  python3 - "$PARITY_DIR/requests.jsonl" <<'PY'
import json, sys, re
rows = [json.loads(line) for line in open(sys.argv[1]) if line.strip()]
if len(rows) < 2:
    print("expected two requests, got", len(rows)); raise SystemExit(1)
def normalise(text):
    text = re.sub(r"/home/malachi/pi/packages/coding-agent", "<PKG>", text)
    text = re.sub(r"/home/malachi/rust-pi", "<PKG>", text)
    # One brand rule set: the same script the frames and fixtures go through.
    import subprocess
    result = subprocess.run(
        ["tools/parity/normalize-brand.sh"], input=text, text=True, capture_output=True
    )
    return result.stdout
tools = [[t["function"]["name"] for t in (r.get("tools") or [])] for r in rows]
print("tool list:", "IDENTICAL" if tools[0] == tools[1] else f"DIFF {tools[0]} vs {tools[1]}")
def system(r):
    content = [m for m in r["messages"] if m["role"] == "system"][0]["content"]
    return content if isinstance(content, str) else "".join(p.get("text", "") for p in content)
a, b = normalise(system(rows[0])), normalise(system(rows[1]))
print("system prompt:", "IDENTICAL" if a == b else "DIFF")
if a != b:
    import difflib
    print("\n".join(list(difflib.unified_diff(a.split("\n"), b.split("\n"), "ts", "rs", lineterm="", n=0))[:40]))
    raise SystemExit(1)
PY
  exit $?
fi

if [ "$MODE" = render ]; then
  # The extension draws its own rows: a custom message through `registerMessageRenderer` and an
  # appended entry through `registerEntryRenderer`. Both rows are compared as text.
  run_turn ts "hi" "/renderprobe"
  run_turn rs "hi" "/renderprobe"
  if diff <(sed 's/\x1b\[[0-9;]*[A-Za-z]//g' "$PARITY_DIR/ext-ts.txt" | tools/parity/normalize-brand.sh) \
          <(sed 's/\x1b\[[0-9;]*[A-Za-z]//g' "$PARITY_DIR/ext-rs.txt" | tools/parity/normalize-brand.sh); then
    echo "extension renderers: IDENTICAL"
  else
    echo "extension renderers: DIFF (left: original, right: port)"
    exit 1
  fi
  exit 0
fi

run_turn ts "TOOLCALL please" "/hookprobe"
run_turn rs "TOOLCALL please" "/hookprobe"
if diff <(tools/parity/normalize-brand.sh < "$PARITY_DIR/hook-ts.log") <(tools/parity/normalize-brand.sh < "$PARITY_DIR/hook-rs.log"); then
  echo "hook dispatch: IDENTICAL"
else
  echo "hook dispatch: DIFF (left: original, right: port)"
  exit 1
fi
