#!/usr/bin/env bash
# Load a directory of extensions through both binaries and compare what each says about them.
#
#   tools/parity/check-project-extensions.sh [extension-dir]
#
# Default directory: `/home/malachi/pi/.pi/extensions` - the original repo's own project extensions,
# which are the ones a user has on disk while working on pi itself. Each extension is loaded alone with
# `--help` (so nothing runs) against the real agent directory, and the two stderr texts are compared.
#
# This is the regression check for the `hyperlink` export: `prompt-url-widget.ts` imports it from
# `@earendil-works/pi-tui`, and before the fix the port refused to load that file with
# `Could not find export 'hyperlink' in module '@earendil-works/pi-tui'` while the original loaded it.
set -uo pipefail

cd "$(dirname "$0")/../.." || exit 1
PI_TS_ENTRY=${PI_TS_ENTRY:-/home/malachi/pi/packages/coding-agent/src/cli.ts}
PI_RS_BIN=${PI_RS_BIN:-$(pwd)/target/debug/dpi}
DIR=${1:-/home/malachi/pi/.pi/extensions}

if [ ! -d "$DIR" ]; then
  echo "no extension directory at $DIR" >&2
  exit 0
fi

status=0
for file in "$DIR"/*.ts "$DIR"/*.js; do
  [ -f "$file" ] || continue
  ts_err=$(cd /tmp && timeout 60 node "$PI_TS_ENTRY" --help -e "$file" 2>&1 >/dev/null)
  rs_err=$(cd /tmp && timeout 60 "$PI_RS_BIN" --help -e "$file" 2>&1 >/dev/null)
  # Only load diagnostics matter; a docs/version line is not an extension problem.
  ts_load=$(printf '%s\n' "$ts_err" | grep -E "Failed to load extension|Error:" | head -3)
  rs_load=$(printf '%s\n' "$rs_err" | grep -E "Failed to load extension|Error:" | head -3)
  name=$(basename "$file")
  if [ "$ts_load" = "$rs_load" ]; then
    echo "$name: IDENTICAL${ts_load:+ (both report: $(printf '%s' "$ts_load" | head -1))}"
  else
    echo "$name: DIFF"
    echo "  ts: ${ts_load:-<no load error>}"
    echo "  rs: ${rs_load:-<no load error>}"
    status=1
  fi
done
exit $status
