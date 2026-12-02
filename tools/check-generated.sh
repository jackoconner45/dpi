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
check "unicode/tables.rs" crates/dpi-tui/src/unicode/tables.rs \
	bash -c 'node tools/gen-unicode-tables.mjs && node tools/gen-script-tables.mjs' || status=1
check "latex/tables.rs" crates/dpi-tui/src/latex/tables.rs \
	node tools/gen-latex-tables.mjs || status=1
check "unicode/casefold.rs" crates/dpi-tui/src/unicode/casefold.rs \
	node tools/gen-casefold-tables.mjs || status=1
check "marked/char_tables.rs" crates/dpi-tui-marked/src/char_tables.rs \
	node tools/gen-marked-char-tables.mjs || status=1

# The ported packages generate their own tables from the original. These emit the table on stdout
# through rustfmt, so a clean regeneration is a byte-for-byte no-op; a fixture generator writes its
# file directly and only needs to leave the tree unchanged.
check "schema/unicode/tables.rs" crates/dpi-schema/src/unicode/tables.rs \
	node tools/gen-schema-unicode-tables.mjs || status=1
check "schema/unicode/nfc_tables.rs" crates/dpi-schema/src/unicode/nfc_tables.rs \
	node tools/gen-schema-nfc-tables.mjs || status=1
# The built-in provider catalog: the table plus one JSON file per provider. The generator emits the
# table through rustfmt, so a clean regeneration is a byte-for-byte no-op, and it rewrites the data
# files only when the original's generated catalog changed.
if node tools/gen-provider-catalog.mjs --check; then
	printf 'ok    providers/all_generated.rs + providers_data/*.json\n'
else
	printf 'DRIFT providers/all_generated.rs - regenerate with: node tools/gen-provider-catalog.mjs\n'
	status=1
fi

for fixture in builders coerce errors; do
	path="crates/dpi-schema/tests/fixtures/$fixture.json"
	before=$(sha256sum "$path" | cut -d' ' -f1)
	VERBOSE=1 node "tools/gen-schema-$fixture.mjs" >/dev/null || { printf 'FAIL  %s - generator errored\n' "$fixture"; status=1; continue; }
	after=$(sha256sum "$path" | cut -d' ' -f1)
	if [ "$before" = "$after" ]; then
		printf 'ok    schema/%s.json\n' "$fixture"
	else
		printf 'DRIFT schema/%s.json - regenerate with: node tools/gen-schema-%s.mjs\n' "$fixture" "$fixture"
		status=1
	fi
done

exit "$status"
