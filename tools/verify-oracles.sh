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
# The telemetry fixture's expected outputs: rendered text for hand-built spans, the recorded
# render of every scripted tree, and the anchored clock's readings.
W_TELEMETRY='targets = [(case, "expected") for case in data["render"]] + [(tree, "renders") for tree in data["trees"] if tree["renders"]] + [(data["clock"], "values")]'
# The MCP fixture holds expected values in several shapes: each client case's recorded outcomes,
# envelopes, notification dispatch, errors, progress, handler calls and close counts; every content
# and output-limit case's converted result; the naming outputs; the validator's verdicts; and the
# generated schemas and model content.
W_MCP='targets = ([(case, "outcomes") for case in data["client"]]
	+ [(case, "messages") for case in data["client"] if case["messages"]]
	+ [(case, "notifications") for case in data["client"] if any(case["notifications"].values())]
	+ [(case, "errors") for case in data["client"] if case["errors"]]
	+ [(case, "progress") for case in data["client"] if case["progress"]]
	+ [(case, "handlerCalls") for case in data["client"] if case["handlerCalls"]]
	+ [(case, "finalCloseCount") for case in data["client"]]
	+ [(case, "result") for case in data["content"]]
	+ [(case, "saved") for case in data["outputLimit"] if case["saved"]]
	+ [(case, "unsaved") for case in data["outputLimit"] if case["unsaved"]]
	+ [(case, "failed") for case in data["outputLimit"] if case["failed"]]
	+ [(case, "name") for case in data["naming"]["toolNameCases"]]
	+ [(case, "namespace") for case in data["naming"]["namespaceCases"]]
	+ [(case, "summary") for case in data["naming"]["summaryCases"]]
	+ [(case, "kind") for case in data["config"]["cases"]]
	+ [(case, "kind") for case in data["config"]["withCheck"]]
	+ [(case, "override") for case in data["config"]["overrides"]]
	+ [(case, "result") for case in data["schemas"]["inputSchemas"]]
	+ [(case, "result") for case in data["schemas"]["resultSchemas"]]
	+ [(case, "result") for case in data["schemas"]["modelContent"]])'
# The ai_types fixture holds one list of cases; the corruption target is the recorded JSON text,
# which is the expected value the Rust types must reproduce byte for byte. The stream scenarios are
# separate: their `observed` list is the expected event order.
W_AITYPES='targets = [(case, "json") for case in data["cases"] if case.get("json")] + [(scenario, "observed") for scenario in data["streams"].values() if scenario.get("observed")]'
# Every group in the ai_utils fixture is a list of `{ name, input, expected }` cases, and `expected`
# is always the recorded answer as JSON text (or the plain string when the answer is a string), so one
# walker covers all of them - every function in the group is asserted against its own expectation.
W_AIUTILS='targets = [(case, "expected") for group in data.values() if isinstance(group, list) for case in group if isinstance(case, dict) and "expected" in case]'
# Each row is `[code point, nfd, nfc]`, so tampering index 2 corrupts the expected NFC of one row.
W_NFC='targets = [(row, 2) for row in data["singles"]] + [(row, 2) for row in data["staged"]]'
# The codemode fixture's expected values: each script's recorded `ok` flag (a bool, so it flips),
# every recorded error message and stack, each limit case's kept output-item count, each rendered
# schema type, declaration text, identifier, sample and signature, and each parsed source's code.
W_CODEMODE='targets = ([(case["record"], "ok") for case in data["scripts"] if isinstance(case["record"], dict) and "ok" in case["record"]]
	+ [(case["record"]["error"], "message") for case in data["scripts"] if isinstance(case["record"], dict) and "error" in case["record"]]
	+ [(case["record"]["error"], "stack") for case in data["scripts"] if isinstance(case["record"], dict) and "error" in case["record"] and "stack" in case["record"]["error"]]
	+ [(case["record"], "outputItems") for case in data["limits"]]
	+ [(case["record"]["error"], "name") for case in data["limits"]]
	+ [(case, "type") for case in data["schemas"]]
	+ [(case, "rendered") for case in data["declarations"]]
	+ [(case, "output") for case in data["identifiers"]]
	+ [(case, "code") for case in data["sources"] if "code" in case]
	+ [(data, "signature")]
	+ [(data, "sample")])'
W_SEARCH='targets = [(case, "matches") for group in ("cases", "windows") for case in data[group] if case["matches"]] + [(case, "lines") for case in data["component"] if case["lines"]] + [(case, "index") for case in data["navigation"] if case["index"] >= 0]'
# The pi-messages fixture's expected values are, per scenario: the recorded body text (the request the
# provider built), the recorded event list, and the recorded terminal message. The request's URL,
# header names and options are inputs the test re-derives, so only these three are corrupted; the
# guarded-index list is a list of scenarios, so it is walked one level deeper.
W_AIPI='targets = [(case, "events") for case in data["scenarios"].values()] + [(case, "result") for case in data["scenarios"].values()] + [(case, "responseChunks") for case in data["scenarios"].values()]'
# The chord fixture's expected values: contract fingerprints (single values, and the `evolved` and
# `schemas` maps one level deeper), `hash64` outputs, error envelopes and the code/reason each rebuilds
# to, every refusal's message, address keys, canonical texts, principal keys and wire texts, join keys and
# the canonical-only refusal.
W_CHORD='targets = (
  [(data["contracts"]["notes"], "fingerprint"), (data["contracts"]["bare"], "fingerprint"),
   (data["contracts"]["store"], "fingerprint"), (data["contracts"]["paramOrder"]["ab"], "fingerprint"),
   (data["contracts"]["paramOrder"]["ba"], "fingerprint")]
  + [(case, "fingerprint") for case in data["contracts"]["evolved"].values()]
  + [(case, "fingerprint") for case in data["contracts"]["schemas"].values() if isinstance(data["contracts"]["schemas"], dict)]
  + [(case, "hash") for case in data["hashes"]]
  + [(case, "code") for case in data["errors"]]
  + [(case, "rebuild") for case in data["errors"]]
  + [(case, "refused") for case in data["badEnvelopes"]]
  + [(case, "ok") for case in data["params"]]
  + [(case, "key") for case in data["params"] if case.get("key")]
  + [(case, "message") for case in data["params"] if case.get("message")]
  + [(case, "key") for case in data["addresses"]]
  + [(case, "text") for case in data["canonical"]]
  + [(case, "key") for case in data["principals"]]
  + [(case, "key") for case in data["joinKeys"]]
  + [(data["canonicalRefusal"], "refused")])'
# The tracker fixture: every scripted step records its emitted ops as JSON text, its materialized value
# as text, and the revision after the step, so the ops text is the field corruption must reach.
W_TRACKER='targets = [(record, "ops") for script in data["scripts"] for record in script["records"] if record.get("ops") is not None] + [(record, "value") for script in data["scripts"] for record in script["records"] if record.get("value") is not None]'
W_MISTRAL='targets = [(case, "events") for case in data["scenarios"].values()] + [(case, "result") for case in data["scenarios"].values()] + [(case, "responseChunks") for case in data["scenarios"].values()]'
# The OpenAI chat-completions fixture: the recorded body text is the request contract, so it is the
# first target; then the event list, the terminal message and the response chunks.
W_OPENAI_COMPLETIONS='targets = [(case["request"], "bodyText") for case in data["scenarios"].values() if case.get("request")] + [(case, "events") for case in data["scenarios"].values()] + [(case, "result") for case in data["scenarios"].values()] + [(case, "responseChunks") for case in data["scenarios"].values()]'

# The agent fixture's expected values, per group: every loop, continuation and agent case records its
# event list, final transcript, termination reason and request summaries; every `runToolCall` case
# records the outcome it produced; every proxy case records its event list and terminal result; and the
# default identity and frozen clock are single expected values.
W_AGENT='targets = ([(case["record"], "events") for group in ("loops", "continuations", "agents") for case in data[group] if case["record"].get("events")]
	+ [(case["record"], "messages") for group in ("loops", "continuations") for case in data[group] if case["record"].get("messages")]
	+ [(case["record"], "termination") for group in ("loops", "continuations", "agents") for case in data[group] if case["record"].get("termination")]
	+ [(case["record"], "toolCallIds") for group in ("loops", "continuations") for case in data[group] if case["record"].get("toolCallIds")]
	+ [(case["record"], "toolCalls") for group in ("loops", "continuations") for case in data[group] if case["record"].get("toolCalls")]
	+ [(case["record"], "requests") for group in ("loops", "continuations", "agents") for case in data[group] if case["record"].get("requests")]
	+ [(case["record"], "state") for case in data["agents"] if "state" in case["record"]]
	+ [(case["record"], "counters") for case in data["agents"] if "counters" in case["record"]]
	+ [(case["record"], "outcome") for case in data["toolCalls"]]
	+ [(case["record"], "updates") for case in data["toolCalls"] if case["record"].get("updates")]
	+ [(case["record"], "hookCalls") for case in data["toolCalls"] if case["record"].get("hookCalls")]
	+ [(case["record"], "events") for case in data["proxies"] if case["record"].get("events")]
	+ [(case["record"], "result") for case in data["proxies"] if case["record"].get("result")]
	+ [(data["defaultIdentity"], "attribution"), (data["clock"], "epochMs")])'

check "codemode_oracle"         crates/pi-codemode/tests/fixtures/codemode.json   "$W_CODEMODE"     -p pi-codemode --test codemode_oracle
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
check "nfc_oracle"              crates/pi-schema/tests/fixtures/nfc.json         "$W_NFC"          -p pi-schema --test nfc_oracle
check "ai_types_oracle"          crates/pi-ai-core/tests/fixtures/ai_types.json      "$W_AITYPES"      -p pi-ai-core --test ai_types_oracle
check "ai_utils_oracle"          crates/pi-ai-core/tests/fixtures/ai_utils.json      "$W_AIUTILS"      -p pi-ai-core --test ai_utils_oracle
check "mistral_oracle"          crates/pi-ai/tests/fixtures/mistral.json         "$W_MISTRAL"      -p pi-ai --test mistral_oracle
check "ai_pi_messages_oracle"    crates/pi-ai/tests/fixtures/pi_messages.json       "$W_AIPI"         -p pi-ai --test pi_messages_oracle
check "openai_completions_oracle" crates/pi-ai/tests/fixtures/openai_completions.json "$W_OPENAI_COMPLETIONS" -p pi-ai --test openai_completions_oracle
# The streaming-JSON fixture: every case carries one `expected`-shaped field per comparison. The
# per-piece steps are what discriminate, so corrupt a step (not only the final snapshot).
W_STREAMING='targets = [(case, "final") for case in data["snapshots"]] + [(case, "steps") for case in data["snapshots"]] + [(case, "results") for case in data["streams"]] + [(case, "repaired") for case in data["jsonParse"]["repaired"]]'
check "streaming_json_oracle"   crates/pi-ai-core/tests/fixtures/streaming_json.json "$W_STREAMING"   -p pi-ai-core --test streaming_json_oracle
check "mcp_oracle"               crates/pi-mcp/tests/fixtures/mcp.json              "$W_MCP"          -p pi-mcp --test mcp_oracle
check "telemetry_oracle"         crates/pi-telemetry/tests/fixtures/telemetry.json  "$W_TELEMETRY"    -p pi-telemetry --test telemetry_oracle
check "chord_oracle"           crates/chord/tests/fixtures/chord_foundation.json   "$W_CHORD"    -p chord --test chord_foundation
check "chord_tracker"        crates/chord/tests/fixtures/chord_tracker.json      "$W_TRACKER"     -p chord --test chord_tracker
check "agent_oracle"             crates/pi-agent/tests/fixtures/agent.json          "$W_AGENT"        -p pi-agent --test agent_oracle

printf '\n%s\n' "$([ "$status" -eq 0 ] && echo 'every oracle compares' || echo 'at least one oracle is vacuous')"
exit "$status"
