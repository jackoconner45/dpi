#!/usr/bin/env bash
# Verify the generated tables still match their generators.
#
# The tables are large and a hand edit is easy to mistake for a generator change, which is exactly
# the kind of drift that silently changes how text is measured or how a formula renders. Regenerating
# and comparing catches it. Every generator emits through rustfmt, so a clean regeneration is a
# byte-for-byte no-op rather than a whitespace argument.
#
# Usage: tools/check-generated.sh   (exit 0 when everything matches)

set -euo pipefail
cd "$(dirname "$0")/.."

check() {
	local name="$1" out="$2"
	shift 2
	if diff -q <("$@") "$out" >/dev/null; then
		printf 'ok    %s\n' "$name"
	else
		printf 'DRIFT %s - regenerate with: %s\n' "$name" "$*"
		diff <("$@") "$out" | head -20
		return 1
	fi
}

status=0
check "unicode/tables.rs" crates/pi-tui/src/unicode/tables.rs \
	bash -c 'node tools/gen-unicode-tables.mjs && node tools/gen-script-tables.mjs' || status=1
check "latex/tables.rs" crates/pi-tui/src/latex/tables.rs \
	node tools/gen-latex-tables.mjs || status=1
check "unicode/casefold.rs" crates/pi-tui/src/unicode/casefold.rs \
	node tools/gen-casefold-tables.mjs || status=1

exit "$status"
