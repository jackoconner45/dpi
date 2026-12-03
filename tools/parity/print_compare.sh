#!/usr/bin/env bash
# Compare one non-interactive (`--print`) turn between the original and the port.
#
#   tools/parity/print_compare.sh ["prompt"]
#
# Both binaries run in the same scratch directory, against the same mock provider, with the same
# flags the TUI matrix uses. The comparison is on stdout and stderr byte for byte, and on the session
# file each turn leaves behind. This is the mode the TUI matrix never touches.
set -u

PROMPT=${1:-say hi}
PARITY_DIR=${PARITY_DIR:-$HOME/.hermes/cache/scratch/parity}
PI_TS_ENTRY=${PI_TS_ENTRY:-/home/malachi/pi/packages/coding-agent/src/cli.ts}
PI_RS_BIN=${PI_RS_BIN:-$(cd "$(dirname "$0")/../.." && pwd)/target/debug/dpi}

run() {
  local which=$1 bin=$2
  local dir=$PARITY_DIR/print-$which
  rm -rf "$dir"; mkdir -p "$dir" "$PARITY_DIR/work"
  cp "$PARITY_DIR/agent/models.json" "$dir/models.json"
  ( cd "$PARITY_DIR/work" && \
    PI_CODING_AGENT_DIR=$dir DPI_CODING_AGENT_DIR=$dir TERM=xterm-256color $bin \
      --offline --model mock/mock-echo-1 \
      --no-extensions --no-mcp --no-skills --no-prompt-templates --no-context-files \
      --print "$PROMPT" > "$dir/stdout.txt" 2> "$dir/stderr.txt"; echo $? > "$dir/code.txt" )
}

run ts "node $PI_TS_ENTRY"
run rs "$PI_RS_BIN"

status=0
compare() {
  local name=$1 a=$2 b=$3
  if diff -q <(tools/parity/normalize-brand.sh < "$a") <(tools/parity/normalize-brand.sh < "$b") > /dev/null 2>&1; then
    echo "print $name: IDENTICAL"
  else
    echo "print $name: DIFF"
    diff <(tools/parity/normalize-brand.sh < "$a") <(tools/parity/normalize-brand.sh < "$b") | head -20
    status=1
  fi
}

compare stdout "$PARITY_DIR/print-ts/stdout.txt" "$PARITY_DIR/print-rs/stdout.txt"
compare stderr "$PARITY_DIR/print-ts/stderr.txt" "$PARITY_DIR/print-rs/stderr.txt"
compare exit "$PARITY_DIR/print-ts/code.txt" "$PARITY_DIR/print-rs/code.txt"
exit $status
