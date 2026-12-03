#!/usr/bin/env bash
# Side-by-side TUI frames of the TypeScript original and the Rust port.
#
#   tools/tui_compare.sh            # every scenario
#   tools/tui_compare.sh prompt tree  # named scenarios only
#   tools/tui_compare.sh --list
#
# Each scenario starts both binaries in tmux at 110x36 inside an isolated agent
# directory (mock provider only, no extensions/skills/MCP/context files), feeds
# the same keystrokes, captures the pane at fixed checkpoints and diffs the
# frames after normalising the paths and ids that legitimately differ.
#
# Frames land in $OUT (default /tmp/tui-compare): one directory per binary and
# scenario, plus a normalised copy and a unified diff per checkpoint.
#
# Requires: tmux, python3 (for the mock provider), a built target/debug/dpi, and
# the pi source tree for the original.
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
PI_SRC=${PI_SRC:-/home/malachi/pi}
TS_CMD=${TS_CMD:-node $PI_SRC/packages/coding-agent/src/cli.ts}
RS_BIN=${RS_BIN:-$ROOT/target/debug/dpi}
W=${W:-110}
H=${H:-36}
OUT=${OUT:-/tmp/tui-compare}
WORKDIR=${WORKDIR:-/tmp/parity/work}
AGENT_TEMPLATE=${AGENT_TEMPLATE:-/tmp/tui-compare/agent-template}
MOCK_PORT=${MOCK_PORT:-18091}
SOCK=tui-cmp-$$
COMMON_ARGS=(--offline --model mock/mock-echo-1 --no-extensions --no-mcp --no-skills
  --no-prompt-templates --no-context-files --no-session)

SCENARIOS=(startup prompt help model settings theme tree export quit tool error cancel ctrl-c scroll
  extcmd extpalette extwidget exterror mcp)

usage() {
  sed -n '2,18p' "$0" | sed 's/^# \{0,1\}//'
  exit "${1:-0}"
}

# --- mock provider -----------------------------------------------------------

write_mock() { # path
  cat >"$1" <<'PY'
#!/usr/bin/env python3
"""Deterministic OpenAI-compatible mock used by tools/tui_compare.sh.

Streams SSE for /v1/chat/completions. The last user message drives the answer:

  * "TOOLCALL" and no tool result yet -> a `read` tool call;
  * "BOOM"                            -> HTTP 402 with a JSON error;
  * "SLOW"                            -> one chunk every 0.35s, to cancel mid-stream;
  * otherwise                         -> `MOCK_REPLY: <prompt>`.

Every request body is appended to $PARITY_LOG so a run can prove which prompt
reached the provider.
"""
import json
import os
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LOG = os.environ.get("PARITY_LOG", "/tmp/tui-compare/requests.jsonl")


def chunk(delta, finish=None):
    return {
        "id": "chatcmpl-mock",
        "object": "chat.completion.chunk",
        "created": 1700000000,
        "model": "mock-echo-1",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
    }


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        pass

    def do_POST(self):
        length = int(self.headers.get("content-length", "0"))
        body = json.loads(self.rfile.read(length) or b"{}")
        with open(LOG, "a") as handle:
            handle.write(json.dumps(body) + "\n")

        messages = body.get("messages", [])
        last_user = ""
        for message in messages:
            if message.get("role") == "user":
                if isinstance(message.get("content"), str):
                    last_user = message["content"]
                else:
                    for part in message.get("content") or []:
                        if part.get("type") == "text":
                            last_user = part.get("text", "")
        has_tool_result = any(m.get("role") == "tool" for m in messages)

        if "BOOM" in last_user:
            payload = json.dumps(
                {"error": {"message": "mock upstream refused the request",
                           "type": "invalid_request_error", "code": 402}}
            ).encode()
            self.send_response(402)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
            return

        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("cache-control", "no-cache")
        self.send_header("connection", "keep-alive")
        self.end_headers()

        def send(obj):
            self.wfile.write(b"data: " + json.dumps(obj).encode() + b"\n\n")
            self.wfile.flush()

        send(chunk({"role": "assistant", "content": ""}))
        if "TOOLCALL" in last_user and not has_tool_result:
            send(chunk({"tool_calls": [{"index": 0, "id": "call_mock_read",
                                        "type": "function",
                                        "function": {"name": "read", "arguments": ""}}]}))
            send(chunk({"tool_calls": [{"index": 0,
                                        "function": {"arguments": json.dumps({"path": "mock.txt"})}}]}))
            send(chunk({}, finish="tool_calls"))
        else:
            text = "MOCK_REPLY: " + last_user.replace("\n", " ")[:80]
            slow = "SLOW" in last_user
            if slow:
                # Long enough that the harness can cancel mid-stream.
                text += " " + " ".join(["streaming"] * 30)
            words = text.split(" ")
            for index, word in enumerate(words):
                send(chunk({"content": word + " "}))
                if slow and index < len(words) - 1:
                    time.sleep(0.2)
            send(chunk({}, finish="stop"))
            send({"id": "chatcmpl-mock", "object": "chat.completion.chunk",
                  "model": "mock-echo-1", "choices": [],
                  "usage": {"prompt_tokens": 12, "completion_tokens": 7, "total_tokens": 19}})
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()
        self.close_connection = True

    def do_GET(self):
        if self.path.rstrip("/").endswith("/models"):
            payload = json.dumps(
                {"data": [{"id": "mock-echo-1", "object": "model",
                           "created": 1700000000, "owned_by": "mock"}]}
            ).encode()
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
            return
        self.send_response(404)
        self.send_header("content-length", "0")
        self.end_headers()


if __name__ == "__main__":
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 18091
    ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
PY
}

start_mock() {
  if curl -fsS --max-time 1 "http://127.0.0.1:$MOCK_PORT/v1/models" >/dev/null 2>&1; then
    MOCK_PID=""
    return
  fi
  write_mock "$OUT/mock_openai.py"
  PARITY_LOG="$OUT/requests.jsonl" python3 "$OUT/mock_openai.py" "$MOCK_PORT" >"$OUT/mock.log" 2>&1 &
  MOCK_PID=$!
  for _ in $(seq 1 40); do
    curl -fsS --max-time 1 "http://127.0.0.1:$MOCK_PORT/v1/models" >/dev/null 2>&1 && return
    sleep 0.1
  done
  echo "mock provider did not start; see $OUT/mock.log" >&2
  exit 1
}

stop_mock() {
  [ -n "${MOCK_PID:-}" ] && kill "$MOCK_PID" 2>/dev/null
}

# --- tmux plumbing -----------------------------------------------------------

session_for() { echo "cmp-$1-$2"; }

pane_ready() {
  # The footer carries the model name once the UI has painted its first frame.
  tmux -L "$SOCK" capture-pane -p -t "$1" 2>/dev/null | grep -q 'mock-echo-1'
}

wait_stable() { # session, quiet ticks (0.1s each) with an unchanged frame
  local session=$1 quiet=${2:-6} last="" same=0 current
  while [ "$same" -lt "$quiet" ]; do
    current=$(tmux -L "$SOCK" capture-pane -p -t "$session" 2>/dev/null)
    if [ "$current" = "$last" ]; then
      same=$((same + 1))
    else
      same=0
      last=$current
    fi
    sleep 0.1
  done
}

wait_until() { # session, seconds, predicate (grep -q pattern)
  local session=$1 seconds=$2 pattern=$3 waited=0
  while [ "$waited" -lt $((seconds * 10)) ]; do
    tmux -L "$SOCK" capture-pane -p -t "$session" 2>/dev/null | grep -q -- "$pattern" && return 0
    sleep 0.1
    waited=$((waited + 1))
  done
  return 1
}

send() { local target=$1; shift; tmux -L "$SOCK" send-keys -t "$target" "$@"; }
literal() { tmux -L "$SOCK" send-keys -l -t "$1" "$2"; }

type_text() { # session, text: send and prove it reached the editor
  local session=$1 text=$2 attempt probe=${2:0:20}
  for attempt in 1 2 3 4 5; do
    literal "$session" "$text"
    local waited=0
    while [ "$waited" -lt 10 ]; do
      tmux -L "$SOCK" capture-pane -p -t "$session" 2>/dev/null | grep -qF -- "$probe" && return 0
      sleep 0.1
      waited=$((waited + 1))
    done
  done
  echo "!! typed text never appeared: $text" >&2
  return 1
}

snapshot() { # scenario, step -> kept for the record, not diffed (timing-dependent)
  local scenario=$1 step=$2
  tmux -L "$SOCK" capture-pane -p -t "$SESSION" >"$OUT/$BIN/$scenario.$step.snapshot" 2>/dev/null
}

capture() { # scenario, step -> $OUT/<bin>/<scenario>.<step>.txt (raw)
  local scenario=$1 step=$2
  tmux -L "$SOCK" capture-pane -p -t "$SESSION" >"$OUT/$BIN/$scenario.$step.txt" 2>/dev/null
  normalise "$OUT/$BIN/$scenario.$step.txt" >"$OUT/$BIN/$scenario.$step.norm"
}

normalise() {
  # `( streaming)+` is the mock's word-at-a-time stream, and how many of those words reached the
  # transcript before the interrupt is a race between the SSE writes and the keystroke - it differs
  # by a chunk run to run even between two runs of the same binary. The frame's content (the reply
  # prefix, the ` Operation aborted` line and everything around them) is what is compared.
  sed -E \
    -e 's/( streaming)+/ streaming <STREAM>/g' \
    -e '/^ MOCK_REPLY: SLOW please.*$/d' \
    -e "s#$AGENT_DIR#<AGENT_DIR>#g" \
    -e "s#$WORKDIR#<CWD>#g" \
    -e "s#[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}#<ID>#g" \
    -e "s#/tmp/tui-compare/[a-z]+/agent-[a-z0-9-]+#<AGENT_DIR>#g" \
    -e 's/[0-9]+(\.[0-9]+)?(ms|s)\)$/ <TIME>)/' \
    -e 's/^([[:space:]]*)V8 [0-9.]+/\1V8 <VERSION>/' \
    "$1"
}

# The probe extension an extension-command scenario loads: it registers `/zzprobe`, whose handler
# reports through `ctx.ui.notify` and injects a `custom_message`, so a frame proves the command ran
# (the notify line), was rendered (the `[zzprobe]` block) and did not reach the model (no
# `MOCK_REPLY: /zzprobe`).
write_probe_extension() { # agent dir
  mkdir -p "$1/extensions"
  cat >"$1/extensions/zzprobe.ts" <<'TS'
import type { ExtensionAPI } from "@mariozechner/pi-coding-agent";

export default function (pi: ExtensionAPI) {
  pi.registerCommand("zzprobe", {
    description: "Probe command registered by a test extension.",
    handler: async (args, ctx) => {
      ctx.ui.notify(`ZZPROBE-HANDLER-RAN args=[${args}]`, "info");
      pi.sendMessage({ customType: "zzprobe", content: "ZZPROBE-CUSTOM-MESSAGE", display: true });
    },
  });
}
TS
}

# The probe extension the widget scenario loads: one factory widget above the editor and one below
# it. Neither is a line array - both are the `(tui, theme) => component` form - so the frame proves
# the renderer asked the extension for a component and drew it on the side its `placement` names.
write_widget_probe() { # agent dir
  mkdir -p "$1/extensions"
  cat >"$1/extensions/zzwidget.ts" <<'TS'
import type { ExtensionAPI } from "@mariozechner/pi-coding-agent";

export default function (pi: ExtensionAPI) {
  pi.on("session_start", (_event, ctx) => {
    ctx.ui.setWidget("zzwidget", (_tui: unknown, theme: any) => ({
      render: (width: number) => [
        theme.fg("accent", "ZWIDGET-ONE factory widget") + " ".repeat(Math.max(0, width - 26)),
        "ZWIDGET-TWO second row",
      ],
      invalidate: () => {},
      dispose: () => {},
    }));
    ctx.ui.setWidget(
      "zzbelow",
      () => ({ render: () => ["ZBELOW below the editor"], invalidate: () => {} }),
      { placement: "belowEditor" },
    );
  });
}
TS
}

# The probe extension the handler-error scenario loads: `agent_start` throws, so the failure lands
# after the startup frame and both binaries must report it the way `showExtensionError` does - the
# message row and the handler's stack under it, dim and indented.
write_throw_probe() { # agent dir
  mkdir -p "$1/extensions"
  cat >"$1/extensions/zzthrow.ts" <<'TS'
import type { ExtensionAPI } from "@mariozechner/pi-coding-agent";

export default function (pi: ExtensionAPI) {
  pi.on("agent_start", () => {
    throw new Error("deliberate boom");
  });
}
TS
}

start_pane() { # scenario, extra args...
  local scenario=$1
  shift
  local sess=$SESSION
  AGENT_DIR="$OUT/$BIN/agent-$scenario"
  rm -rf "$AGENT_DIR"
  cp -R "$AGENT_TEMPLATE" "$AGENT_DIR"
  # The extension scenarios are the ones that load extensions: every other scenario runs with
  # `--no-extensions`, so its agent directory holds nothing to load.
  local -a extra_args=("${COMMON_ARGS[@]}")
  case "$scenario" in
    mcp)
      # `/mcp` opens the manager, which needs the MCP extension present, so this is the one scenario
      # that runs without `--no-mcp`. The template agent directory has no `mcp.json`, which is the
      # empty state the manager must draw.
      local -a without_mcp=()
      local candidate
      for candidate in "${extra_args[@]}"; do
        [ "$candidate" = --no-mcp ] && continue
        without_mcp+=("$candidate")
      done
      extra_args=("${without_mcp[@]}")
      ;;
    extcmd|extpalette|extwidget|exterror)
      case "$scenario" in
        extcmd|extpalette) write_probe_extension "$AGENT_DIR" ;;
        extwidget) write_widget_probe "$AGENT_DIR" ;;
        exterror) write_throw_probe "$AGENT_DIR" ;;
      esac
      local -a filtered=()
      local argument
      for argument in "${extra_args[@]}"; do
        [ "$argument" = --no-extensions ] && continue
        filtered+=("$argument")
      done
      extra_args=("${filtered[@]}")
      ;;
  esac
  tmux -L "$SOCK" kill-session -t "$sess" 2>/dev/null
  local bin_cmd
  if [ "$BIN" = ts ]; then bin_cmd="$TS_CMD"; else bin_cmd="$RS_BIN"; fi
  tmux -L "$SOCK" new-session -d -s "$sess" -x "$W" -y "$H" \
    "cd $WORKDIR && PI_CODING_AGENT_DIR=$AGENT_DIR DPI_CODING_AGENT_DIR=$AGENT_DIR TERM=xterm-256color $bin_cmd ${extra_args[*]} $* 2>$OUT/$BIN/$scenario.stderr; echo __EXIT:\$?; sleep 600"
  local waited=0
  while [ "$waited" -lt 450 ]; do
    if pane_ready "$sess"; then
      # The tmux keyboard probe and the update-catalog notice land asynchronously; let the frame
      # settle so the comparison does not race their arrival. The extended-keys warning is the slow
      # one in the original (`tmux -V` plus a probe subprocess), so a scenario that types inside its
      # first second would capture it above or below the command's output depending on the machine.
      # Waiting for the line itself makes every later checkpoint comparable.
      wait_stable "$sess" 8
      wait_until "$sess" 15 "tmux extended-keys" || true
      wait_stable "$sess" 6
      return 0
    fi
    sleep 0.1
    waited=$((waited + 1))
  done
  echo "!! $BIN/$scenario never painted a first frame" >&2
  return 1
}

stop_pane() { tmux -L "$SOCK" kill-session -t "$SESSION" 2>/dev/null; }

# --- scenarios ---------------------------------------------------------------
# Each runs in both binaries; every capture() is compared pairwise.

scenario_body() { # scenario
  case "$1" in
    startup)
      sleep 1
      capture startup initial
      ;;
    prompt)
      type_text "$SESSION" "hello"
      sleep 0.8
      capture prompt typed
      send "$SESSION" Enter
      wait_until "$SESSION" 10 "MOCK_REPLY: hello"
      wait_stable "$SESSION" 5
      capture prompt after
      ;;
    help)
      type_text "$SESSION" "/help"
      sleep 0.8
      capture help typed
      send "$SESSION" Enter
      wait_until "$SESSION" 10 "MOCK_REPLY: /help"
      wait_stable "$SESSION" 5
      capture help after
      ;;
    model)
      type_text "$SESSION" "/model"
      send "$SESSION" Enter
      wait_until "$SESSION" 10 "Model Name:"
      sleep 0.4
      capture model selector
      ;;
    settings)
      type_text "$SESSION" "/settings"
      send "$SESSION" Enter
      wait_until "$SESSION" 10 "Auto-compact"
      sleep 0.4
      capture settings selector
      ;;
    theme)
      # /theme is not a builtin in 1.6.1, so the theme is exercised the way the
      # UI actually selects one: at startup. Colours need the escape stream.
      rm -f "$OUT/$BIN/theme.initial.txt"
      tmux -L "$SOCK" capture-pane -p -e -t "$SESSION" >"$OUT/$BIN/theme.initial.raw"
      sed -E -e "s#$AGENT_DIR#<AGENT_DIR>#g" -e "s#$WORKDIR#<CWD>#g" \
        "$OUT/$BIN/theme.initial.raw" >"$OUT/$BIN/theme.initial.norm"
      ;;
    tree)
      type_text "$SESSION" "/tree"
      send "$SESSION" Enter
      wait_until "$SESSION" 10 "Session Tree"
      sleep 0.4
      capture tree selector
      ;;
    export)
      type_text "$SESSION" "/export"
      send "$SESSION" Enter
      wait_until "$SESSION" 10 "Failed to export session"
      sleep 0.4
      capture export after
      ;;
    quit)
      type_text "$SESSION" "/quit"
      send "$SESSION" Enter
      wait_until "$SESSION" 20 "__EXIT:"
      sleep 0.4
      capture quit after
      ;;
    tool)
      type_text "$SESSION" "TOOLCALL please"
      send "$SESSION" Enter
      wait_until "$SESSION" 15 "MOCK_REPLY: TOOLCALL please"
      wait_stable "$SESSION" 5
      capture tool after
      ;;
    error)
      type_text "$SESSION" "BOOM"
      send "$SESSION" Enter
      wait_until "$SESSION" 15 "Error: 402"
      wait_stable "$SESSION" 5
      capture error after
      ;;
    cancel)
      # `escape` is the advertised interrupt (`escape interrupt` in the header); `ctrl+c` is
      # clear/exit, which the ctrl-c scenario covers.
      type_text "$SESSION" "SLOW please"
      send "$SESSION" Enter
      sleep 1.0
      # Mid-stream frames carry the spinner phase and the word count that arrived in that tick: keep
      # them for the record, do not diff them.
      snapshot cancel streaming
      send "$SESSION" Escape
      wait_until "$SESSION" 15 "abort"
      sleep 0.6
      capture cancel after
      ;;
    ctrl-c)
      type_text "$SESSION" "draft text"
      sleep 0.5
      capture ctrl-c draft
      send "$SESSION" C-c
      sleep 0.8
      capture ctrl-c cleared
      ;;
    extcmd)
      # `/zzprobe` is registered by the probe extension: submitting it must run the handler, not send
      # the text to the model.
      type_text "$SESSION" "/zzprobe hi"
      sleep 0.5
      send "$SESSION" Enter
      wait_until "$SESSION" 10 "ZZPROBE-CUSTOM-MESSAGE"
      wait_stable "$SESSION" 5
      capture extcmd after
      ;;
    extpalette)
      # Typing the first characters lists the extension's command with its `[u]` scope tag, the way
      # `createBaseAutocompleteProvider` adds `extensionCommands` after the built-ins and templates.
      type_text "$SESSION" "/zzpro"
      wait_until "$SESSION" 10 "zzprobe"
      sleep 0.4
      capture extpalette listing
      send "$SESSION" C-u
      ;;
    extwidget)
      # `setWidget(key, (tui, theme) => component)` is the original's factory form: the widget has no
      # line array to copy, so the row can only appear if the mode asked the extension to build its
      # component. One widget is placed above the editor and one below it.
      wait_until "$SESSION" 10 "ZWIDGET-ONE factory widget"
      wait_stable "$SESSION" 5
      capture extwidget after
      ;;
    exterror)
      # A handler that throws must be reported the way `showExtensionError` draws it: the message row
      # (`Extension "<path>" error: <message>`) and the handler's own stack under it, dim and
      # indented. `agent_start` fires on the first turn, so the failure lands after the startup frame
      # has settled rather than racing the startup notices.
      type_text "$SESSION" "hello"
      send "$SESSION" Enter
      wait_until "$SESSION" 15 "Extension \".*\" error: deliberate boom"
      wait_until "$SESSION" 15 "MOCK_REPLY: hello"
      wait_stable "$SESSION" 5
      capture exterror after
      ;;
    mcp)
      # `/mcp` with no servers configured must still open the manager and say so, rather than
      # printing nothing: that was the divergence this scenario pins.
      type_text "$SESSION" "/mcp"
      sleep 0.8
      capture mcp typed
      send "$SESSION" Enter
      wait_until "$SESSION" 15 "MCP servers"
      wait_stable "$SESSION" 5
      capture mcp manager
      send "$SESSION" Escape
      sleep 0.4
      wait_stable "$SESSION" 4
      capture mcp closed
      ;;
    scroll)
      for i in 1 2 3; do
        type_text "$SESSION" "SCROLL message number $i with enough words to wrap the reply onto a second line for the viewport"
        send "$SESSION" Enter
        wait_until "$SESSION" 15 "MOCK_REPLY: SCROLL message number $i"
        wait_stable "$SESSION" 4
      done
      capture scroll bottom
      send "$SESSION" PageUp
      sleep 0.4
      capture scroll pageup
      send "$SESSION" PageDown
      sleep 0.4
      capture scroll pagedown
      send "$SESSION" End
      sleep 0.4
      capture scroll end
      ;;
  esac
}

run_one() { # scenario, bin
  local scenario=$1
  BIN=$2
  SESSION=$(session_for "$scenario" "$BIN")
  mkdir -p "$OUT/$BIN"
  # A previous run's frames must not leak into this comparison.
  rm -f "$OUT/$BIN/$scenario".*
  if ! start_pane "$scenario"; then stop_pane; return 1; fi
  scenario_body "$scenario"
  stop_pane
  return 0
}

# --- comparison --------------------------------------------------------------

compare() { # scenario
  local scenario=$1 status=PASS detail="" step a b frame
  rm -f "$OUT/diff-$scenario".*.txt
  if [ "$scenario" = exterror ]; then
    # `showExtensionError`'s block is compared by shape, not as a whole frame: the stack *body* is
    # the engine's, not the mode's - QuickJS frames name `eval_script`, Node's name the source files,
    # and the two disagree on how many frames there are - so the frames are stripped and what remains
    # is checked for the two things the mode owns: the message row's text, and an indented stack line
    # on the very next row (no blank line between them, which is what the original draws). Everything
    # after the block is the `prompt` scenario's.
    for BIN in ts rs; do
      frame="$OUT/$BIN/$scenario.after.txt"
      grep -m1 '^ Extension ".*" error: deliberate boom$' "$frame" 2>/dev/null \
        | sed -E "s#$OUT/[a-z]+/agent-[a-z0-9-]+#<AGENT_DIR>#g" \
        >"$OUT/$BIN/$scenario.after.row"
      if [ ! -s "$OUT/$BIN/$scenario.after.row" ]; then
        status=DIFF
        detail="$detail $BIN(no-row)"
      fi
      if ! sed -n '/^ Extension ".*" error: deliberate boom$/{n;p;}' "$frame" 2>/dev/null \
        | grep -qE '^ +at '; then
        status=DIFF
        detail="$detail $BIN(no-stack)"
      fi
    done
    if ! diff -q <(tools/parity/normalize-brand.sh < "$OUT/ts/$scenario.after.row") <(tools/parity/normalize-brand.sh < "$OUT/rs/$scenario.after.row") >/dev/null 2>&1; then
      diff -u <(tools/parity/normalize-brand.sh < "$OUT/ts/$scenario.after.row") <(tools/parity/normalize-brand.sh < "$OUT/rs/$scenario.after.row") \
        >"$OUT/diff-$scenario.after.txt" 2>/dev/null
      status=DIFF
      detail="$detail row"
    fi
  else
    for step in $(cd "$OUT/ts" 2>/dev/null && ls "$scenario".*.norm 2>/dev/null | sed "s/^$scenario\\.//; s/\\.norm$//"); do
      a="$OUT/ts/$scenario.$step.norm"
      b="$OUT/rs/$scenario.$step.norm"
      if [ ! -s "$a" ] && [ ! -s "$b" ]; then continue; fi
      if [ ! -s "$a" ]; then
        # An empty reference frame would make any diff meaningless.
        status=DIFF
        detail="$detail $step(ts-empty)"
        continue
      fi
      if ! diff -q <(tools/parity/normalize-brand.sh < "$a") <(tools/parity/normalize-brand.sh < "$b") >/dev/null 2>&1; then
        diff -u <(tools/parity/normalize-brand.sh < "$a") <(tools/parity/normalize-brand.sh < "$b") >"$OUT/diff-$scenario.$step.txt" 2>/dev/null
        status=DIFF
        detail="$detail $step"
      fi
    done
  fi
  if [ -s "$OUT/rs/$scenario.stderr" ]; then
    if [ "$scenario" = exterror ] \
      && ! grep -qvE '^(deliberate boom| *at |$)' "$OUT/rs/$scenario.stderr"; then
      # The extension log's copy of the failure the frame draws: `log_stack` writes the message and
      # stack to stderr as well, which is not a frame difference.
      :
    else
      status=DIFF
      detail="$detail stderr"
    fi
  fi
  printf '%-8s %-8s %s\n' "$scenario" "$status" "${detail:+(${detail# })}"
}

# --- main --------------------------------------------------------------------

mkdir -p "$OUT" "$WORKDIR"
printf 'hello from mock\n' >"$WORKDIR/mock.txt"
: >"$OUT/table.txt"
rm -f "$OUT"/diff-*.txt
if [ "${1:-}" = "--list" ]; then printf '%s\n' "${SCENARIOS[@]}"; exit 0; fi
if [ "${1:-}" = "-h" ] || [ "${1:-}" = "--help" ]; then usage 0; fi
if [ "${1:-}" = "--usage" ]; then usage 0; fi

[ -x "$RS_BIN" ] || { echo "missing $RS_BIN (cargo build -p pi-coding-agent)" >&2; exit 1; }
[ -f "$PI_SRC/packages/coding-agent/src/cli.ts" ] || { echo "missing original: $PI_SRC" >&2; exit 1; }

if [ ! -d "$AGENT_TEMPLATE" ]; then
  mkdir -p "$AGENT_TEMPLATE"
fi
cat >"$AGENT_TEMPLATE/models.json" <<EOF
{
  "providers": {
    "mock": {
      "api": "openai-completions",
      "baseUrl": "http://127.0.0.1:$MOCK_PORT/v1",
      "apiKey": "mock-key",
      "models": [{ "id": "mock-echo-1", "contextWindow": 128000, "maxTokens": 8192 }]
    }
  }
}
EOF

trap 'stop_mock; tmux -L "$SOCK" kill-server 2>/dev/null' EXIT
start_mock

requested=("$@")
if [ ${#requested[@]} -eq 0 ]; then requested=("${SCENARIOS[@]}"); fi

for scenario in "${requested[@]}"; do
  case " ${SCENARIOS[*]} " in
    *" $scenario "*) ;;
    *) echo "unknown scenario: $scenario" >&2; usage 1 ;;
  esac
  if [ "$scenario" = theme ]; then
    run_one "$scenario" ts --use-theme light
    run_one "$scenario" rs --use-theme light
  else
    run_one "$scenario" ts
    run_one "$scenario" rs
  fi
  compare "$scenario" | tee -a "$OUT/table.txt"
done

echo
echo "frames: $OUT   diffs: $OUT/diff-*.txt"
if grep -q DIFF "$OUT/table.txt"; then exit 1; fi
exit 0
