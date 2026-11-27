#!/usr/bin/env bash
# Prove each oracle suite actually compares, rather than passing vacuously.
#
# A suite that asserts against an empty list, a fixture that records nothing, or a test that skips
# its cases looks exactly like a suite that passes because the port is correct. The only cheap way
# to tell them apart is to corrupt a value in the fixture and confirm the test fails.
#
# Corrupting the WRONG field proves nothing: these fixtures hold both the inputs (a query, a text, a
# width) and the expected outputs. Flip an input and the test still passes, because the port
# recomputes a self-consistent answer for the new input. So each suite names the JSON fields that
# hold expected values, and only those are corrupted.
#
# Each suite is tried at up to three corrupted fields, so one field the test happens not to read
# cannot produce a false VACUOUS verdict.
#
# Usage: tools/verify-oracles.sh

set -uo pipefail
cd "$(dirname "$0")/.."

backup_dir=$(mktemp -d)
trap 'rm -rf "$backup_dir"' EXIT

status=0
checked=0

# check <label> <fixture> <expected-value-walker> <cargo args...>
#
# `expected-value-walker` is Python appended after the fixture is loaded as `data`; it must set
# `targets` to a list of (container, key) pairs holding expected values.
check() {
	local label="$1" fixture="$2" walker="$3"
	shift 3

	if [ ! -f "$fixture" ]; then
		printf 'SKIP  %s (no fixture)\n' "$label"
		return
	fi

	local original="$backup_dir/$checked.orig"
	cp "$fixture" "$original"
	checked=$((checked + 1))

	local verdict="VACUOUS"
	local tried=0
	while [ "$tried" -lt 3 ]; do
		if ! python3 - "$fixture" "$tried" <<PY
import json, sys
path, index = sys.argv[1], int(sys.argv[2])
with open(path) as handle:
	data = json.load(handle)

targets = []
$walker

if not targets:
	sys.exit(f"walker found no expected values in {path}")
container, key = targets[index % len(targets)]
value = container[key]
if isinstance(value, bool):
	container[key] = not value
elif isinstance(value, str):
	container[key] = value + "\u0000TAMPERED"
elif isinstance(value, int):
	container[key] = value + 1000003
elif isinstance(value, float):
	container[key] = value + 1000.5
elif isinstance(value, list) and value:
	container[key] = list(value) + ["TAMPERED"]
elif value is None:
	container[key] = "TAMPERED"
else:
	sys.exit("unsupported value type")

with open(path, "w") as handle:
	json.dump(data, handle)
PY
		then
			break
		fi

		if ! cargo test -q "$@" >/dev/null 2>&1; then
			verdict="ok"
			break
		fi
		tried=$((tried + 1))
		cp "$original" "$fixture"
	done

	cp "$original" "$fixture"
	if [ "$verdict" = "ok" ]; then
		printf 'ok    %s\n' "$label"
	else
		printf 'VACUOUS %s - passed against %d corrupted expected values\n' "$label" "$tried"
		status=1
	fi
}

# Expected-value walkers, one per fixture shape.

W_WIDTH='targets = [(run, 2) for run in data["widthRuns"]] + [(case, "width") for case in data["cases"]]'
W_TRANSFORM='targets = [(case, "lines") for case in data["wrap"]] + [(case, "result") for case in data["truncate"]] + [(case, "byColumn") for case in data["slice"]] + [(case, "result") for case in data["background"]]'
W_KEYS='targets = [(case, "key") for case in data["parseCases"]] + [(case, "value") for case in data["builderCases"]] + [(case, "kittyPrintable") for case in data["decodeCases"]]'
W_COLORS='targets = [(entry, "hex") for entry in data["indexed"]] + [(entry, "hex") for entry in data["rgb"]] + [(entry, "oklch") for entry in data["oklch"]] + [(entry, "hex") for entry in data["okhsl"]]'
W_FUZZY='targets = [(case["result"], "score") for case in data["matches"]] + [(case, "backward") for case in data["navigation"]] + [(case, "forward") for case in data["navigation"]]'
W_LATEX='targets = [(case, "result") for case in data["inline"] if case["result"] is not None] + [(case, "result") for case in data["display"] if case["result"] is not None]'
W_EDITOR='targets = [(step, "render") for script in data["scripts"] for step in script["steps"] if step.get("render")]'
W_COMPONENTS='targets = [(case, "renders") for case in data["input"]] + [(case, "renders") for case in data["selectList"]] + [(case, "renders") for case in data["settingsList"]] + [(case, "renders") for case in data["loader"]]'
W_RENDER='targets = [(scenario["frames"], 0) for scenario in data["scenarios"] if scenario["frames"]]'
W_AUTOCOMPLETE='targets = [(case, "pathPrefix") for case in data["tokens"] if case.get("pathPrefix") is not None] + [(case, "result") for case in data["paths"]]'
W_MARKDOWN='targets = [(doc["base"]["tokens"][0], "raw") for doc in data["docs"] if doc["base"]["tokens"]]'
W_IMAGE='targets = [(case, "sequence") for group in data.values() if isinstance(group, list) for case in group if isinstance(case, dict) and "sequence" in case]'
# The markdown render fixture has three expected-value shapes: top-level sections and list entries
# that hold `renders` (one list of lines per width), and streaming steps that hold an `actual`.
W_MDRENDER='targets = [(case, "renders") for case in data.values() if isinstance(case, dict) and "renders" in case] + [(case, "renders") for group in data.values() if isinstance(group, list) for case in group if isinstance(case, dict) and "renders" in case] + [(case, "actual") for case in data["streaming"]]'
W_WHEEL='targets = [(case, "counts") for case in data["timing"]] + [(case, "counts") for case in data["directions"]] + [(case, "counts") for case in data["fixed"]] + [(case, "counts") for case in data["unaccelerated"]]'
W_SEARCH='targets = [(case, "matches") for group in ("cases", "windows") for case in data[group] if case["matches"]] + [(case, "lines") for case in data["component"] if case["lines"]] + [(case, "index") for case in data["navigation"] if case["index"] >= 0]'

check "width_oracle"             crates/pi-tui/tests/fixtures/width.json            "$W_WIDTH"        -p pi-tui --test width_oracle
check "transform_oracle"         crates/pi-tui/tests/fixtures/transform.json        "$W_TRANSFORM"    -p pi-tui --test transform_oracle
check "keys_oracle"              crates/pi-tui/tests/fixtures/keys.json             "$W_KEYS"         -p pi-tui --test keys_oracle
check "colors_oracle"            crates/pi-tui/tests/fixtures/colors.json           "$W_COLORS"       -p pi-tui --test colors_oracle
check "fuzzy_oracle"             crates/pi-tui/tests/fixtures/fuzzy.json            "$W_FUZZY"        -p pi-tui --test fuzzy_oracle
check "latex_oracle"             crates/pi-tui/tests/fixtures/latex.json            "$W_LATEX"        -p pi-tui --test latex_oracle
check "editor_oracle"            crates/pi-tui/tests/fixtures/editor.json           "$W_EDITOR"       -p pi-tui --test editor_oracle
check "components_oracle"        crates/pi-tui/tests/fixtures/components.json       "$W_COMPONENTS"   -p pi-tui --test components_oracle
check "render_oracle"            crates/pi-tui/tests/fixtures/render.json           "$W_RENDER"       -p pi-tui --test render_oracle
check "autocomplete_oracle"      crates/pi-tui/tests/fixtures/autocomplete.json     "$W_AUTOCOMPLETE" -p pi-tui --test autocomplete_oracle
check "markdown_oracle"          crates/pi-tui-marked/tests/fixtures/markdown.json  "$W_MARKDOWN"     -p pi-tui-marked --test markdown_oracle
check "terminal_image_oracle"    crates/pi-tui/tests/fixtures/terminal_image.json   "$W_IMAGE"        -p pi-tui --test terminal_image_oracle
check "markdown_render_oracle"   crates/pi-tui/tests/fixtures/markdown_render.json  "$W_MDRENDER"     -p pi-tui --test markdown_render_oracle
check "alt_screen_search_oracle" crates/pi-tui/tests/fixtures/alt_screen_search.json "$W_SEARCH"      -p pi-tui --test alt_screen_search_oracle
check "wheel_scroll_oracle"      crates/pi-tui/tests/fixtures/wheel_scroll.json      "$W_WHEEL"        -p pi-tui --test wheel_scroll_oracle

printf '\n%s\n' "$([ "$status" -eq 0 ] && echo 'every oracle compares' || echo 'at least one oracle is vacuous')"
exit "$status"
