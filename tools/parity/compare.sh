#!/usr/bin/env bash
# Run every TUI scenario against both binaries and report which frames differ.
#
#   tools/parity/compare.sh [scenario...]
#
# Starts the mock provider if nothing is listening on 18080, then for each scenario runs
# tools/parity/probe.sh for the original and the port and diffs the captured frames with SGR colour
# escapes stripped (a colour difference is a difference too, but stripping keeps the diff readable;
# pass PARITY_KEEP_COLOUR=1 to compare the raw bytes instead).
#
# A scenario that reports DIFF can be flaky under load: startup and streaming speed differ between
# node and the Rust binary, and a frame captured mid-stream differs by construction. Re-run it before
# treating the diff as real.
set -uo pipefail

cd "$(dirname "$0")/../.." || exit 1
PARITY_DIR=${PARITY_DIR:-$HOME/.hermes/cache/scratch/parity}
PARITY_SOCKET=${PARITY_SOCKET:-parity}
export PARITY_DIR PARITY_SOCKET
mkdir -p "$PARITY_DIR/work" "$PARITY_DIR/agent"

if ! printf '{"providers":{"mock":{"api":"openai-completions","baseUrl":"http://127.0.0.1:18080/v1","apiKey":"mock-key","models":[{"id":"mock-echo-1","contextWindow":128000,"maxTokens":8192}]}}}' \
  > "$PARITY_DIR/agent/models.json"; then
  echo "cannot write $PARITY_DIR/agent/models.json" >&2
  exit 1
fi

if ! (exec 3<>/dev/tcp/127.0.0.1/18080) 2>/dev/null; then
  python3 tools/parity/mock_openai.py 18080 > "$PARITY_DIR/mock.log" 2>&1 &
  sleep 1
fi

scenarios=("$@")
if [ ${#scenarios[@]} -eq 0 ]; then
  scenarios=(prompt help model settings theme tree export quit tool error cancel scroll
             session changelog hotkeys name skills mcp copy fork debug reload
             bash bashskip expand interrupt multiturn compact
             thinking scoped trust login logout resume clone new modelsearch)
fi

strip() {
  if [ "${PARITY_KEEP_COLOUR:-0}" = 1 ]; then cat "$1"; else sed 's/\x1b\[[0-9;]*[A-Za-z]//g' "$1"; fi | sed -E \
    -e 's/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/<id>/g' \
    -e 's#probe-(ts|rs)-#probe-#g' \
    -e 's/Pane is dead \(status ([0-9]+), [^)]*\)/Pane is dead (status \1)/' | brand_normalize
}

# The original still names itself `pi`; the port names itself `dpi`. One shared rule set maps the
# original's brand to the port's, exactly as `tools/brand.mjs` maps a recording, so a frame comparison
# is about behaviour rather than about the name.
brand_normalize() {
  node -e 'import("./tools/brand.mjs").then(({brandText}) => {
    let text = ""; process.stdin.setEncoding("utf8");
    process.stdin.on("data", (chunk) => { text += chunk; });
    process.stdin.on("end", () => process.stdout.write(brandText(text, ["words"])));
  });'
}

status=0
for sc in "${scenarios[@]}"; do
  tools/parity/probe.sh ts "$sc" > /dev/null 2>&1
  tools/parity/probe.sh rs "$sc" > /dev/null 2>&1
  ts_frame=$PARITY_DIR/probe-ts-$sc-after.txt
  rs_frame=$PARITY_DIR/probe-rs-$sc-after.txt
  if diff -q <(strip "$ts_frame" 2>/dev/null) <(strip "$rs_frame" 2>/dev/null) > /dev/null 2>&1; then
    printf '%-10s IDENTICAL\n' "$sc"
  else
    printf '%-10s DIFF\n' "$sc"
    diff <(strip "$ts_frame" 2>/dev/null) <(strip "$rs_frame" 2>/dev/null) | head -20
    status=1
  fi
done
exit $status
