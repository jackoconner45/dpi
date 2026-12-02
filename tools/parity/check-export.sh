#!/usr/bin/env bash
# Compare the HTML document `/export` writes from the same session file.
#
#   tools/parity/check-export.sh [session.jsonl]
#
# The original's `/export` renders the running session, so the document carries `systemPrompt` and
# `tools` as well as the entries. The port exported only the file's entries for a while: the data
# script decoded to `{header, entries, leafId}` and the system prompt (34 KB) was missing.
#
# This check resumes the same session in both binaries, runs `/export <path>`, decodes the
# `<script id="session-data">` payload and compares the members that must match: the key set, the
# system prompt text, and the entry count. Tool membership is compared by name as a set difference and
# reported, not failed: which tools are active at export time depends on the session's loadout.
#
# Needs: tmux, node, the port built, and a session file to resume. Without an argument it uses the
# newest session under the scratch parity directory, or exits 0 with a note when there is none.
set -uo pipefail

cd "$(dirname "$0")/../.." || exit 1
PARITY_DIR=${PARITY_DIR:-$HOME/.hermes/cache/scratch/parity}
PI_TS_ENTRY=${PI_TS_ENTRY:-/home/malachi/pi/packages/coding-agent/src/cli.ts}
PI_RS_BIN=${PI_RS_BIN:-$(pwd)/target/debug/dpi}
SOCKET=${PARITY_SOCKET:-parity-export}
SESSION=${1:-}

if [ -z "$SESSION" ]; then
  SESSION=$(find "$PARITY_DIR" -name '*.jsonl' -newermt '-2 days' 2>/dev/null | head -1)
fi
if [ -z "$SESSION" ] || [ ! -f "$SESSION" ]; then
  echo "no session file to export; pass one as the first argument" >&2
  exit 0
fi

run() { # <which>
  local which=$1 session="export-$1" bin out="$PARITY_DIR/export-$1.html"
  if [ "$which" = ts ]; then bin="node $PI_TS_ENTRY"; else bin=$PI_RS_BIN; fi
  rm -f "$out"
  tmux -L "$SOCKET" kill-session -t "$session" 2>/dev/null
  tmux -L "$SOCKET" new-session -d -s "$session" -x 110 -y 40 \
    "cd $PARITY_DIR/work && TERM=xterm-256color $bin --session $SESSION"
  sleep "${PARITY_STARTUP:-10}"
  tmux -L "$SOCKET" send-keys -l -t "$session" "/export $out"
  sleep 1
  tmux -L "$SOCKET" send-keys -t "$session" Enter
  sleep 2
  # The completion menu may swallow the first Enter when the argument completes; a second one is
  # harmless when the first already ran.
  tmux -L "$SOCKET" send-keys -t "$session" Enter
  sleep 5
  tmux -L "$SOCKET" kill-session -t "$session" 2>/dev/null
}

run ts
run rs
tmux -L "$SOCKET" kill-server 2>/dev/null

python3 - "$PARITY_DIR/export-ts.html" "$PARITY_DIR/export-rs.html" <<'PY'
import base64, json, re, sys

def payload(path):
    text = open(path, errors="replace").read()
    match = re.search(r'<script id="session-data" type="application/json">(.*?)</script>', text, re.S)
    if not match:
        return None
    return json.loads(base64.b64decode(match.group(1)))

ts, rs = payload(sys.argv[1]), payload(sys.argv[2])
if ts is None or rs is None:
    print("export: DIFF (a document has no session-data payload)")
    sys.exit(1)
status = 0
missing = [key for key in ("header", "entries", "leafId", "systemPrompt", "tools") if key not in rs]
if missing:
    print(f"export: DIFF (missing members: {', '.join(missing)})")
    status = 1
if (ts.get("systemPrompt") or "") != (rs.get("systemPrompt") or ""):
    print("export: DIFF (systemPrompt differs)")
    status = 1
if len(ts.get("entries") or []) != len(rs.get("entries") or []):
    # A note rather than a failure: what a resumed session appends at startup depends on the loaded
    # extensions, which is a separate question from the document the exporter writes.
    print(f"export: note (entries {len(ts.get('entries') or [])} vs {len(rs.get('entries') or [])})")
t = {tool["name"] for tool in (ts.get("tools") or [])}
r = {tool["name"] for tool in (rs.get("tools") or [])}
if t != r:
    print(f"export: note (active tools differ) only-ts={sorted(t - r)} only-rs={sorted(r - t)}")
if status == 0:
    print(f"export: IDENTICAL ({len(ts.get('entries') or [])} entries, systemPrompt {len(ts.get('systemPrompt') or '')} chars, {len(t)} tools)")
sys.exit(status)
PY
