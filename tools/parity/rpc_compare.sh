#!/usr/bin/env bash
# Compare one RPC exchange between the original and the port.
#
#   tools/parity/rpc_compare.sh
#
# Feeds both binaries the same JSONL on stdin, in `--mode rpc`, and diffs what they write back.
# Ids and timestamps are normalised, since two runs - of the original alone - do not share them.
set -u

PARITY_DIR=${PARITY_DIR:-$HOME/.hermes/cache/scratch/parity}
PI_TS_ENTRY=${PI_TS_ENTRY:-/home/malachi/pi/packages/coding-agent/src/cli.ts}
PI_RS_BIN=${PI_RS_BIN:-$(cd "$(dirname "$0")/../.." && pwd)/target/debug/dpi}

run() {
  local which=$1 bin=$2
  local dir=$PARITY_DIR/rpc-$which
  rm -rf "$dir"; mkdir -p "$dir" "$PARITY_DIR/work"
  cp "$PARITY_DIR/agent/models.json" "$dir/models.json"
  ( cd "$PARITY_DIR/work" && \
    printf '%s\n' '{"id":"1","type":"prompt","message":"say hi"}' \
    | PI_CODING_AGENT_DIR=$dir DPI_CODING_AGENT_DIR=$dir TERM=xterm-256color timeout 60 $bin \
        --offline --model mock/mock-echo-1 \
        --no-extensions --no-mcp --no-skills --no-prompt-templates --no-context-files \
        --no-session --mode rpc > "$dir/stdout.txt" 2> "$dir/stderr.txt"; echo $? > "$dir/code.txt" )
}

run ts "node $PI_TS_ENTRY"
run rs "$PI_RS_BIN"

# Each side names its own checkout in the `docs` system-prompt section: the original points at
# `packages/coding-agent`, the port at the repository root. That path is correct for whichever
# binary is running, so it is normalised per side rather than compared; everything else in the
# section still has to match byte for byte.
TS_ROOT=${PI_TS_ROOT:-/home/malachi/pi/packages/coding-agent}
RS_ROOT=${PI_RS_ROOT:-$(cd "$(dirname "$0")/../.." && pwd)}

normalise() {
  local file=$1 root=$2
  sed -E \
    -e 's/"(id|sessionId|timestamp|createdAt|time)":("[^"]*"|[0-9.]+)/"\1":"<x>"/g' \
    -e 's/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/<id>/g' \
    -e "s#${root}#<repo>#g" "$file"
}

status=0
compare() {
  local name=$1 a=$2 b=$3
  if diff -q <(normalise "$a" "$TS_ROOT" | tools/parity/normalize-brand.sh) <(normalise "$b" "$RS_ROOT" | tools/parity/normalize-brand.sh) > /dev/null 2>&1; then
    echo "rpc $name: IDENTICAL"
  else
    echo "rpc $name: DIFF"
    diff <(normalise "$a" "$TS_ROOT" | tools/parity/normalize-brand.sh) <(normalise "$b" "$RS_ROOT" | tools/parity/normalize-brand.sh) | head -20
    status=1
  fi
}

compare stdout "$PARITY_DIR/rpc-ts/stdout.txt" "$PARITY_DIR/rpc-rs/stdout.txt"
compare stderr "$PARITY_DIR/rpc-ts/stderr.txt" "$PARITY_DIR/rpc-rs/stderr.txt"
compare exit "$PARITY_DIR/rpc-ts/code.txt" "$PARITY_DIR/rpc-rs/code.txt"
exit $status
