#!/usr/bin/env bash
# Run one TUI scenario against one binary and capture the frames it draws.
#
#   tools/parity/probe.sh <ts|rs> <scenario>
#
# Scenarios: prompt help model settings theme tree export quit tool error cancel scroll
#            session changelog hotkeys name skills mcp copy fork debug reload
#            bash bashskip expand interrupt multiturn compact
#
# Needs: tmux, the mock provider on 127.0.0.1:18080 (tools/parity/mock_openai.py), and
# $PI_TS_ENTRY for the original (default: the TypeScript CLI in ~/pi) / $PI_RS_BIN for the port.
# Frames land in $PARITY_DIR/probe-<which>-<scenario>-after.txt so compare.sh can diff them.
set -u

WHICH=${1:?usage: probe.sh <ts|rs> <scenario>}
SC=${2:?usage: probe.sh <ts|rs> <scenario>}
PARITY_DIR=${PARITY_DIR:-$HOME/.hermes/cache/scratch/parity}
PI_TS_ENTRY=${PI_TS_ENTRY:-/home/malachi/pi/packages/coding-agent/src/cli.ts}
PI_RS_BIN=${PI_RS_BIN:-$(cd "$(dirname "$0")/../.." && pwd)/target/debug/dpi}
SOCKET=${PARITY_SOCKET:-parity}

DIR=$PARITY_DIR/probe-$WHICH-$SC
rm -rf "$DIR"; mkdir -p "$DIR" "$PARITY_DIR/work"
cp "$PARITY_DIR/agent/models.json" "$DIR/models.json"

S=probe-$WHICH-$SC
tmux -L "$SOCKET" kill-session -t "$S" 2>/dev/null
if [ "$WHICH" = ts ]; then BIN="node $PI_TS_ENTRY"; else BIN=$PI_RS_BIN; fi

tmux -L "$SOCKET" new-session -d -s "$S" -x 110 -y 36 \
  "cd $PARITY_DIR/work && PI_CODING_AGENT_DIR=$DIR DPI_CODING_AGENT_DIR=$DIR TERM=xterm-256color $BIN --offline --model mock/mock-echo-1 \
   --no-extensions --no-mcp --no-skills --no-prompt-templates --no-context-files --no-session"

cap() { tmux -L "$SOCKET" capture-pane -p -t "$S" > "$PARITY_DIR/probe-$WHICH-$SC-$1.txt"; }

# Captures once the frame has stopped changing, rather than after a fixed delay.
#
# A turn that is still streaming when the capture runs differs between the two binaries by
# construction - the original's node process starts and streams slower - which showed up as scenarios
# that alternated between IDENTICAL and DIFF with no code change between runs. Two equal consecutive
# captures mean the screen has settled, so the comparison is of finished frames.
cap_stable() {
  local out="$PARITY_DIR/probe-$WHICH-$SC-$1.txt" previous="" current=""
  for _ in $(seq 1 60); do
    current=$(tmux -L "$SOCKET" capture-pane -p -t "$S" 2>/dev/null)
    if [ -n "$previous" ] && [ "$current" = "$previous" ]; then
      printf '%s\n' "$current" > "$out"
      return
    fi
    previous=$current
    sleep 0.5
  done
  printf '%s\n' "$current" > "$out"
}
key() { tmux -L "$SOCKET" send-keys -t "$S" "$@"; }
lit() { tmux -L "$SOCKET" send-keys -l -t "$S" "$1"; }
# The pane outlives the process, so a scenario that quits can read both the last frame and the exit
# status. Without it a fast exit takes the whole session with it and the capture is empty, which is a
# race rather than a diff.
tmux -L "$SOCKET" set-window-option -t "$S" remain-on-exit on 2>/dev/null

# Waits until the startup frame has stopped changing, rather than for a fixed delay.
#
# The original is a node process and its startup time moves with the machine's load; a keystroke sent
# before its editor mounts is echoed and then swallowed, which reads as "the command never ran". Two
# equal consecutive captures mean the UI is up and idle, at whatever speed that took. `PARITY_STARTUP`
# is the floor, so a fast machine still pays it.
wait_ready() {
  sleep "${PARITY_STARTUP:-6}"
  local previous="" current=""
  for _ in $(seq 1 40); do
    current=$(tmux -L "$SOCKET" capture-pane -p -t "$S" 2>/dev/null)
    if [ -n "$previous" ] && [ "$current" = "$previous" ]; then return; fi
    previous=$current
    sleep 0.5
  done
}

wait_ready
cap start
case "$SC" in
  prompt)   lit "hi"; sleep 1; key Enter; cap_stable after ;;
  help)     lit "/help"; sleep 1; key Enter; sleep 3; cap after ;;
  model)    lit "/model"; sleep 1; key Enter; sleep 3; cap after ;;
  settings) lit "/settings"; sleep 1; key Enter; sleep 3; cap after ;;
  theme)    lit "/theme"; sleep 1; key Enter; sleep 3; cap after ;;
  tree)     lit "/tree"; sleep 1; key Enter; sleep 3; cap after ;;
  export)   lit "/export"; sleep 1; key Enter; sleep 3; cap after ;;
  quit)     lit "/quit"; sleep 1; key Enter
            # Wait for the process itself rather than a fixed delay: the frame left on the pane and the
            # exit status are both worth comparing, and neither exists until it has finished.
            for _ in $(seq 1 40); do
              [ "$(tmux -L "$SOCKET" list-panes -t "$S" -F '#{pane_dead}' 2>/dev/null)" = 1 ] && break
              sleep 0.25
            done
            { echo "exit: $(tmux -L "$SOCKET" list-panes -t "$S" -F '#{pane_dead_status}' 2>/dev/null)"
              tmux -L "$SOCKET" capture-pane -p -t "$S" 2>/dev/null
            } > "$PARITY_DIR/probe-$WHICH-$SC-after.txt" ;;
  tool)     lit "TOOLCALL please"; sleep 1; key Enter; cap_stable after ;;
  error)    lit "BOOM"; sleep 1; key Enter; cap_stable after ;;
  cancel)   lit "slow question"; sleep 1; key Enter; sleep 0.7; key C-c; sleep 3; cap after ;;
  scroll)   lit "hi"; key Enter; sleep 3
            for i in 1 2 3 4 5; do lit "line $i"; key Enter; sleep 0.6; done
            sleep 3; key PageUp; sleep 1; cap pageup
            key PageDown; sleep 1; cap pagedown
            key End; sleep 1; cap end ;;
  # The block runs past the fold, so the view is scrolled to the end before the capture or the
  # last lines - the cache-warming section - would never be compared.
  session)  lit "/session"; sleep 1; key Enter; sleep 3; key End; sleep 1; cap after ;;
  changelog) lit "/changelog"; sleep 1; key Enter; sleep 3; cap after ;;
  hotkeys)  lit "/hotkeys"; sleep 1; key Enter; sleep 3; cap after ;;
  name)     lit "/name parity probe"; sleep 1; key Enter; sleep 3; cap after ;;
  skills)   lit "/skills"; sleep 1; key Enter; sleep 3; cap after ;;
  mcp)      lit "/mcp"; sleep 1; key Enter; sleep 3; cap after ;;
  copy)     lit "/copy"; sleep 1; key Enter; sleep 3; cap after ;;
  fork)     lit "/fork"; sleep 1; key Enter; sleep 3; cap after ;;
  debug)    lit "/debug"; sleep 1; key Enter; sleep 3; cap after ;;
  # The reload re-reads every resource, so the frame settles later than the other commands'; a short
  # wait captured the editor mid-clear and reported a diff that was only timing.
  reload)   lit "/reload"; sleep 1; key Enter; sleep 6; cap after ;;
  # `!` only starts a bash command once the editor is ready, and the execution block appears when the
  # child exits; four seconds was enough for the port and not always for the original, which made this
  # scenario alternate between the two verdicts.
  bash)     lit "!echo parity-bash"; sleep 1.5; key Enter; sleep 8; cap after ;;
  bashskip) lit "!!echo parity-skip"; sleep 1.5; key Enter; sleep 8; cap after ;;
  expand)   lit "hi"; key Enter; cap_stable settled; key C-o; cap_stable after ;;
  interrupt) lit "ls"; sleep 0.5; key C-u; sleep 0.3; cap after ;;
  # Two turns in one session: the second request replays the first turn's assistant message, so the
  # transcript, the footer's token counts and the request shape are all exercised twice over.
  multiturn) lit "hi"; key Enter; cap_stable first; lit "again"; key Enter; cap_stable after ;;
  # `/compact` on a transcript with something in it: the summary request, the boundary entry and the
  # status line. It refuses with "Nothing to compact" only when the session is too small, which is why
  # the turn runs first.
  compact)  lit "hi"; key Enter; sleep 4; lit "/compact"; sleep 1; key Enter; sleep 8; key End; sleep 1; cap after ;;
  # Selector-command coverage: every builtin that opens a picker, opened and left on its first frame.
  thinking) lit "/thinking"; sleep 1; key Enter; sleep 2; cap after; key Escape; sleep 1; cap dismissed ;;
  scoped)   lit "/scoped-models"; sleep 1; key Enter; sleep 3; cap after; key Escape; sleep 1; cap dismissed ;;
  trust)    lit "/trust"; sleep 1; key Enter; sleep 2; cap after; key Escape; sleep 1; cap dismissed ;;
  login)    lit "/login"; sleep 1; key Enter; sleep 3; cap after; key Escape; sleep 1; cap dismissed ;;
  logout)   lit "/logout"; sleep 1; key Enter; sleep 2; cap after; key Escape; sleep 1; cap dismissed ;;
  resume)   lit "/resume"; sleep 1; key Enter; sleep 3; cap after; key Escape; sleep 1; cap dismissed ;;
  clone)    lit "/clone"; sleep 1; key Enter; sleep 2; cap after ;;
  new)      lit "/new"; sleep 1; key Enter; sleep 2; cap after ;;
  # `/model` filtered: the fuzzy list is what the user navigates, not just the empty selector.
  modelsearch) lit "/model"; sleep 1; key Enter; sleep 2; lit "mock"; sleep 2; cap after; key Escape; sleep 1; cap dismissed ;;
  *) echo "unknown scenario: $SC" >&2; exit 2 ;;
esac
tmux -L "$SOCKET" kill-session -t "$S" 2>/dev/null
echo "captured $PARITY_DIR/probe-$WHICH-$SC-*.txt"
