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
elif isinstance(value, dict) and value:
	# An object expected value (a schema, an identity) is compared as JSON, so corrupting one leaf
	# deep is what the test will see. Corrupting the outermost key would be no different, but a
	# dict has no addition operator and used to abort the whole walk, which reported a suite as
	# vacuous when it had expected values all along.
	leaf_key = next(iter(value))
	leaf = value[leaf_key]
	if isinstance(leaf, str):
		value[leaf_key] = leaf + "\u0000TAMPERED"
	elif isinstance(leaf, bool):
		value[leaf_key] = not leaf
	elif isinstance(leaf, int):
		value[leaf_key] = leaf + 1000003
	elif isinstance(leaf, float):
		value[leaf_key] = leaf + 1000.5
	elif isinstance(leaf, list):
		value[leaf_key] = list(leaf) + ["TAMPERED"]
	else:
		# A nested object: replace it outright, which no test can mistake for an input.
		value[leaf_key] = "TAMPERED"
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
W_EDITOR='targets = [(step, "render") for script in data["scripts"] for step in script["steps"] if step.get("render")] + [(case, "focus") for case in data["mouse"]]'
W_STDIN_BUFFER='targets = [(step, "emitted") for case in data["cases"] for step in case["steps"] if step.get("emitted")] + [(case, "buffered") for case in data["cases"] if case.get("buffered")] + [(case, "sequenceTimeoutMs") for case in data["cases"]] + [(case, "escapeTimeoutMs") for case in data["cases"]]'
W_COMPONENTS='targets = [(case, "renders") for case in data["scrollView"]["renders"] if case.get("renders")] + [(state, "scrollTop") for trace in data["scrollView"]["traces"] for state in trace["states"]] + [(case, "renders") for case in data["altScreenFlash"] if case.get("renders")] + [(case, "renders") for case in data["input"]] + [(case, "renders") for case in data["selectList"]] + [(case, "renders") for case in data["settingsList"]] + [(case, "renders") for case in data["loader"]] + [(case, "renders") for case in data["box"]]'
W_RENDER='targets = [(scenario["frames"], len(scenario["frames"]) - 1) for scenario in data["scenarios"] if len(scenario["frames"]) > 1] + [(scenario["frames"], 0) for scenario in data["scenarios"] if scenario["frames"]]'
W_AUTOCOMPLETE='targets = [(case, "pathPrefix") for case in data["tokens"] if case.get("pathPrefix") is not None] + [(case, "result") for case in data["paths"]]'
W_MARKDOWN='targets = [(doc["base"]["tokens"][0], "raw") for doc in data["docs"] if doc["base"]["tokens"]]'
W_TERMINAL='targets = [(case, "parsed") for case in data["negotiation"] if case.get("parsed") is not None] + [(case, "timeoutMs") for case in data["escapeTimeout"]]'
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
# Every group in the ai_retry fixture is a list of `{ name, input, expected }` cases, and `expected`
# is the recorded answer as text: a delay, a `true`/`false` verdict, a callback trace, or the JSON of
# the ids a sequence produced. One walker covers all four groups.
W_AIRETRY='targets = [(case, "expected") for group in data.values() if isinstance(group, list) for case in group if isinstance(case, dict) and "expected" in case]'
# The provider catalog fixture records the original's construction per provider (id, name, base URL,
# auth names, api set, model counts), one number row per model, and the full model objects of the
# sampled providers. Every one of those is an expected value the Rust catalog is compared with.
W_PROVIDERS='targets = [(row, "name") for row in data["providers"]] + [(row, "chat") for row in data["providers"]] + [(row, "baseUrl") for row in data["providers"] if row.get("baseUrl")] + [(model, "maxTokens") for row in data["providers"] for model in row["models"] if isinstance(model.get("maxTokens"), (int, float))] + [(model, "name") for group in data["samples"].values() for model in group]'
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
# The documents fixture: every scripted step records its addresses' values as text, the frames their
# watches got (each frame's ops and value), the commit's counts and whether it threw. Corrupt exactly
# those: a step's recorded value, a frame's ops, a recorded count, and a recorded error code.
W_DOCUMENTS='targets = (
  [(address, "value") for script in data["scripts"] for record in script["records"] for address in record["addresses"] if address.get("value")]
  + [(frame, "ops") for script in data["scripts"] for record in script["records"] for frame in record["frames"] if frame.get("ops")]
  + [(frame, "value") for script in data["scripts"] for record in script["records"] for frame in record["frames"] if frame.get("value")]
  + [(record["stats"], "ops") for script in data["scripts"] for record in script["records"] if record.get("stats")]
  + [(record["error"], "code") for script in data["scripts"] for record in script["records"] if record.get("error")])'
W_MISTRAL='targets = [(case, "events") for case in data["scenarios"].values()] + [(case, "result") for case in data["scenarios"].values()] + [(case, "responseChunks") for case in data["scenarios"].values()]'
# The Google fixtures share one shape: per scenario the recorded body text (the request contract its
# converters fix the member order of), the event list, the terminal message and the response chunks.
W_GOOGLE='targets = [(case["request"], "bodyText") for case in data["scenarios"].values() if case.get("request")] + [(case, "events") for case in data["scenarios"].values()] + [(case, "result") for case in data["scenarios"].values()] + [(case, "responseChunks") for case in data["scenarios"].values()]'
# The OpenAI chat-completions fixture: the recorded body text is the request contract, so it is the
# first target; then the event list, the terminal message and the response chunks.
W_OPENAI_COMPLETIONS='targets = [(case["request"], "bodyText") for case in data["scenarios"].values() if case.get("request")] + [(case, "events") for case in data["scenarios"].values()] + [(case, "result") for case in data["scenarios"].values()] + [(case, "responseChunks") for case in data["scenarios"].values()]'
# The OpenAI Responses fixture records the same three things; the body text comes first because its
# member order is the request contract, and the response chunks are what the scripted fetch returns.
# The Anthropic fixture records every request of a scenario (`requests`, and `request` as the first),
# so the body text of each is the request contract; then the event list, the terminal message and the
# response chunks. A multi-request scenario's chunks live under `passes`, so `responseChunks` is only
# a target where it was recorded.
W_ANTHROPIC='targets = [(request, "bodyText") for case in data["scenarios"].values() for request in case["requests"]] + [(case, "events") for case in data["scenarios"].values()] + [(case, "result") for case in data["scenarios"].values()] + [(case, "responseChunks") for case in data["scenarios"].values() if case.get("responseChunks")]'
W_OPENAI_RESPONSES='targets = [(case["request"], "bodyText") for case in data["scenarios"].values() if case.get("request")] + [(case, "events") for case in data["scenarios"].values()] + [(case, "result") for case in data["scenarios"].values()] + [(case, "responseChunks") for case in data["scenarios"].values()]'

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

check "codemode_oracle"         crates/dpi-codemode/tests/fixtures/codemode.json   "$W_CODEMODE"     -p pi-codemode --test codemode_oracle
check "width_oracle"             crates/dpi-tui/tests/fixtures/width.json            "$W_WIDTH"        -p pi-tui --test width_oracle
check "transform_oracle"         crates/dpi-tui/tests/fixtures/transform.json        "$W_TRANSFORM"    -p pi-tui --test transform_oracle
check "keys_oracle"              crates/dpi-tui/tests/fixtures/keys.json             "$W_KEYS"         -p pi-tui --test keys_oracle
check "colors_oracle"            crates/dpi-tui/tests/fixtures/colors.json           "$W_COLORS"       -p pi-tui --test colors_oracle
check "fuzzy_oracle"             crates/dpi-tui/tests/fixtures/fuzzy.json            "$W_FUZZY"        -p pi-tui --test fuzzy_oracle
check "latex_oracle"             crates/dpi-tui/tests/fixtures/latex.json            "$W_LATEX"        -p pi-tui --test latex_oracle
check "editor_oracle"            crates/dpi-tui/tests/fixtures/editor.json           "$W_EDITOR"       -p pi-tui --test editor_oracle
check "components_oracle"        crates/dpi-tui/tests/fixtures/components.json       "$W_COMPONENTS"   -p pi-tui --test components_oracle
check "render_oracle"            crates/dpi-tui/tests/fixtures/render.json           "$W_RENDER"       -p pi-tui --test render_oracle
check "stdin_buffer_oracle"      crates/dpi-tui/tests/fixtures/stdin_buffer.json     "$W_STDIN_BUFFER" -p pi-tui --test stdin_buffer_oracle
check "autocomplete_oracle"      crates/dpi-tui/tests/fixtures/autocomplete.json     "$W_AUTOCOMPLETE" -p pi-tui --test autocomplete_oracle
check "markdown_oracle"          crates/dpi-tui-marked/tests/fixtures/markdown.json  "$W_MARKDOWN"     -p pi-tui-marked --test markdown_oracle
check "terminal_image_oracle"    crates/dpi-tui/tests/fixtures/terminal_image.json   "$W_IMAGE"        -p pi-tui --test terminal_image_oracle
check "terminal_oracle"          crates/dpi-tui/tests/fixtures/terminal.json         "$W_TERMINAL"     -p pi-tui --test terminal_oracle
check "markdown_render_oracle"   crates/dpi-tui/tests/fixtures/markdown_render.json  "$W_MDRENDER"     -p pi-tui --test markdown_render_oracle
check "alt_screen_search_oracle" crates/dpi-tui/tests/fixtures/alt_screen_search.json "$W_SEARCH"      -p pi-tui --test alt_screen_search_oracle
check "wheel_scroll_oracle"      crates/dpi-tui/tests/fixtures/wheel_scroll.json      "$W_WHEEL"        -p pi-tui --test wheel_scroll_oracle
check "nfc_oracle"              crates/dpi-schema/tests/fixtures/nfc.json         "$W_NFC"          -p pi-schema --test nfc_oracle
check "ai_retry_oracle"          crates/dpi-ai/tests/fixtures/ai_retry.json         "$W_AIRETRY"      -p pi-ai --test ai_retry_oracle
check "ai_types_oracle"          crates/dpi-ai-core/tests/fixtures/ai_types.json      "$W_AITYPES"      -p pi-ai-core --test ai_types_oracle
check "ai_providers_oracle"      crates/dpi-ai/tests/fixtures/providers.json         "$W_PROVIDERS"    -p pi-ai --test providers_all_oracle
# The cache-warming policy: the refresh delay per lifetime, the prompt-cache lifetime per retention
# tier, each replayability verdict, every spread option, and every warm-or-stop decision with its four
# monetary figures. A decision is where a wrong rate or a swapped probability shows, so each figure is
# a target as well as the verdict itself.
W_CACHE_WARMING='targets = (
  [(case, "delayMs") for case in data["delays"] if case["delayMs"] is not None]
  + [(case, "ttlMs") for case in data["ttl"] if case["ttlMs"] is not None]
  + [(case, "replayable") for case in data["replay"]]
  + [(case["decision"], "expectedSavings") for case in data["decisions"]]
  + [(case["decision"], "warmCost") for case in data["decisions"]]
  + [(case["decision"], "missCost") for case in data["decisions"]]
  + [(case["decision"], "action") for case in data["decisions"]]
  + [(case["decision"], "economicsAvailable") for case in data["decisions"]]
  + [(data["requestOptions"]["refreshed"], "maxTokens")])'
check "ai_cache_warming"         crates/dpi-ai/tests/fixtures/cache_warming.json        "$W_CACHE_WARMING" -p pi-ai --test cache_warming
check "ai_utils_oracle"          crates/dpi-ai-core/tests/fixtures/ai_utils.json      "$W_AIUTILS"      -p pi-ai-core --test ai_utils_oracle
check "mistral_oracle"          crates/dpi-ai/tests/fixtures/mistral.json         "$W_MISTRAL"      -p pi-ai --test mistral_oracle
check "google_generative_ai_oracle" crates/dpi-ai/tests/fixtures/google_generative_ai.json "$W_GOOGLE" -p pi-ai --test google_generative_ai_oracle
check "google_vertex_oracle"     crates/dpi-ai/tests/fixtures/google_vertex.json     "$W_GOOGLE" -p pi-ai --test google_vertex_oracle
check "ai_pi_messages_oracle"    crates/dpi-ai/tests/fixtures/dpi_messages.json       "$W_AIPI"         -p pi-ai --test pi_messages_oracle
check "openai_completions_oracle" crates/dpi-ai/tests/fixtures/openai_completions.json "$W_OPENAI_COMPLETIONS" -p pi-ai --test openai_completions_oracle
check "openai_responses_oracle"  crates/dpi-ai/tests/fixtures/openai_responses.json  "$W_OPENAI_RESPONSES"  -p pi-ai --test openai_responses_oracle
check "anthropic_oracle"       crates/dpi-ai/tests/fixtures/anthropic.json     "$W_ANTHROPIC"    -p pi-ai --test anthropic_oracle
# The streaming-JSON fixture: every case carries one `expected`-shaped field per comparison. The
# per-piece steps are what discriminate, so corrupt a step (not only the final snapshot).
W_STREAMING='targets = [(case, "final") for case in data["snapshots"]] + [(case, "steps") for case in data["snapshots"]] + [(case, "results") for case in data["streams"]] + [(case, "repaired") for case in data["jsonParse"]["repaired"]]'
check "streaming_json_oracle"   crates/dpi-ai-core/tests/fixtures/streaming_json.json "$W_STREAMING"   -p pi-ai-core --test streaming_json_oracle
check "mcp_oracle"               crates/dpi-mcp/tests/fixtures/mcp.json              "$W_MCP"          -p pi-mcp --test mcp_oracle
check "telemetry_oracle"         crates/dpi-telemetry/tests/fixtures/telemetry.json  "$W_TELEMETRY"    -p pi-telemetry --test telemetry_oracle
check "chord_oracle"           crates/chord/tests/fixtures/chord_foundation.json   "$W_CHORD"    -p chord --test chord_foundation
check "chord_tracker"        crates/chord/tests/fixtures/chord_tracker.json      "$W_TRACKER"     -p chord --test chord_tracker
check "chord_documents"      crates/chord/tests/fixtures/chord_documents.json    "$W_DOCUMENTS"   -p chord --test chord_documents
check "agent_oracle"             crates/dpi-agent/tests/fixtures/agent.json          "$W_AGENT"        -p pi-agent --test agent_oracle
# The coding agent's transcript entries and conversion. The expected values are the recorded entry
# objects, the rendered texts and the converted message list; the inputs are the case names.
W_CODING_AGENT_MESSAGES='targets = [(case["message"], "content") for case in data["bash"] if "content" in case["message"]] + [(case, "text") for case in data["bash"]] + [(case, "truncationNote") for case in data["bash"]] + [(case, "message") for case in data["custom"]] + [(data["convert"], "converted") for _ in [0]]'
# The coding agent's MCP configuration, trust store and session cwd. Every group has its own expected
# values: the validator's verdict and the entry it returns, the per-tool exposure, the matcher's
# results, the log lines, the loaded servers and their errors, the byte-exact text of an edited
# `mcp.json`, the radius plan, the trust store's options and its written file, and the session-cwd
# messages. Corrupting an `error` or a `text` is what separates a real comparison from a vacuous one.
W_CODING_AGENT_MCP='targets = ([(case, "error") for case in data["validation"]]
	+ [(case, "config") for case in data["validation"] if case["config"] is not None]
	+ [(case, "kind") for case in data["validation"] if case["kind"] is not None]
	+ [(case, "exposure") for case in data["toolExposure"]]
	+ [(case, "results") for case in data["matcher"]]
	+ [(case, "isMcp") for case in data["isMcpToolName"]]
	+ [(case, "ok") for case in data["cwdCallback"]]
	+ [(case, "errors") for case in data["loadConfig"] if case["errors"]]
	+ [(case, "servers") for case in data["loadConfig"] if case["servers"]]
	+ [(case, "autoEnableCodemode") for case in data["loadConfig"] if case["autoEnableCodemode"] is not None]
	+ [(case, "projectConfig") for case in data["loadConfig"] if case["projectConfig"] is not None]
	+ [(case, "text") for case in data["edit"] if case["text"] is not None]
	+ [(case, "error") for case in data["edit"] if case["error"] is not None]
	+ [(case, "result") for case in data["edit"] if case["result"] is not None]
	+ [(case, "line") for case in data["log"]]
	+ [(case, "plan") for case in data["radius"] if case["plan"] is not None]
	+ [(case, "options") for case in data["trustOptions"]]
	+ [(case, "parent") for case in data["trustParent"]]
	+ [(case, "decision") for case in data["trustLookup"]["queries"]]
	+ [(case, "path") for case in data["trustLookup"]["queries"] if case["path"] is not None]
	+ [(data["trustWrite"], "text")]
	+ [(data["trustWrite"], "after")]
	+ [(case, "queries") for case in [data["trustResources"]]]
	+ [(case, "issue") for case in data["sessionCwd"] if case["issue"] is not None]
	+ [(case, "error") for case in data["sessionCwd"] if case["error"] is not None]
	+ [(case, "options") for case in data["sessionCwd"] if case["options"] is not None])'
check "coding_agent_messages"   crates/dpi-coding-agent/tests/fixtures/coding_agent_messages.json "$W_CODING_AGENT_MESSAGES" -p pi-coding-agent --test coding_agent_messages
# The coding agent's leaf utilities. The expected values live in seven groups, each a different
# shape: the conversion results, the decoded entities, the rebuilt links, the comparison results and
# the parsed git sources. Every group's output field is a target, so no group can pass vacuously.
W_CODING_AGENT_LEAF='targets = (
  [(case, "html") for case in data["ansi"]]
  + [(case, "stripped") for case in data["ansi"]]
  + [(case, "decoded") for case in data["html"]["entities"] if case["decoded"] is not None]
  + [(case, "results") for case in data["html"]["at"]]
  + [(case, "entries") for case in data["changelog"]["parse"]]
  + [(case, "result") for case in data["changelog"]["links"]]
  + [(case, "result") for case in data["changelog"]["compare"]]
  + [(case, "result") for case in data["changelog"]["newEntries"] if case["result"] is not None]
  + [(case, "result") for case in data["versions"]["compare"]]
  + [(case, "result") for case in data["versions"]["newer"]]
  + [(case, "result") for case in data["versions"]["errorText"]]
  + [(case, "result") for case in data["git"] if case["result"] is not None]
  + [(case, "result") for case in data["bugReport"]["redactUrls"]]
  + [(case, "result") for case in data["bugReport"]["redactJson"]]
  + [(case, "files") for case in data["bugReport"]["files"]]
  + [(case, "result") for case in data["bugReport"]["archiveNames"]]
  + [(case, "result") for case in data["httpDispatcher"]["parse"] if case["result"] is not None]
  + [(case, "result") for case in data["httpDispatcher"]["format"]]
  + [(case, "result") for case in data["syntaxHighlight"]]
  + [(case, "calls") for case in data["managementHttp"]["retryable"]]
  + [(case, "calls") for case in data["managementHttp"]["retryCounts"]]
  + [(case, "calls") for case in data["managementHttp"]["transportFailureCounts"]])'
check "coding_agent_leaf"   crates/dpi-coding-agent/tests/fixtures/coding_agent_leaf.json "$W_CODING_AGENT_LEAF" -p pi-coding-agent --test coding_agent_leaf
check "coding_agent_mcp"        crates/dpi-coding-agent/tests/fixtures/coding_agent_mcp.json "$W_CODING_AGENT_MCP" -p pi-coding-agent --test coding_agent_mcp

# The file-tools fixture: every group is a list of cases and every case records its answer as JSON
# text under `expected`, so one walker covers truncation, the ANSI scanner, the JSON stripper, the
# signature sniffing, the paths, the shell configuration, the output files and the accumulator.
W_CODING_AGENT_TOOLS='targets = [(case, "expected") for group in data.values() if isinstance(group, list) for case in group if isinstance(case, dict) and "expected" in case]'
check "coding_agent_tools"    crates/dpi-coding-agent/tests/fixtures/coding_agent_tools.json "$W_CODING_AGENT_TOOLS" -p pi-coding-agent --test coding_agent_tools
# The edit-diff fixture: every group is a list of cases recording its answer as JSON text, except
# `applyEditsToNormalizedContent`, whose answer is an `ok` envelope around a value.
W_CODING_AGENT_EDIT_TOOLS='targets = ([(case, "expected") for case in data["normalizeToLF"]]
  + [(case, "expected") for case in data["normalizeForFuzzyMatch"]]
  + [(case, "expected") for case in data["fuzzyFindText"]]
  + [(case, "expected") for case in data["applyEditsToNormalizedContent"]]
  + [(case, "expected") for case in data["applyReplacementsToOriginal"]]
  + [(case, "expected") for group in ("generateDiffString", "generateUnifiedPatch", "generateEditDiff", "computeEditsDiff") for case in data[group]])'
check "coding_agent_edit_tools" crates/dpi-coding-agent/tests/fixtures/coding_agent_edit_tools.json "$W_CODING_AGENT_EDIT_TOOLS" -p pi-coding-agent --test coding_agent_edit_tools
# The built-in tools fixture: the definitions group carries an answer per case, and each execution
# group records `{ok, value}` or `{ok:false, error}`. The wrappers below are the envelopes, so the
# corruption has to reach the recorded `expected` text itself.
W_CODING_AGENT_BUILTIN_TOOLS='targets = [(case, "expected") for group in data.values() if isinstance(group, list) for case in group if isinstance(case, dict) and "expected" in case]'
check "coding_agent_builtin_tools" crates/dpi-coding-agent/tests/fixtures/coding_agent_builtin_tools.json "$W_CODING_AGENT_BUILTIN_TOOLS" -p pi-coding-agent --test coding_agent_builtin_tools
W_CODING_AGENT_TOOL_SEARCH='targets = [(case, "expected") for group in data.values() if isinstance(group, list) for case in group if isinstance(case, dict) and "expected" in case]'
check "coding_agent_tool_search" crates/dpi-coding-agent/tests/fixtures/coding_agent_tool_search.json "$W_CODING_AGENT_TOOL_SEARCH" -p pi-coding-agent --test coding_agent_tool_search
# The Rust extension contract. Its expected values are the event tags the original's union declares,
# so the corruption is a missing or renamed event rather than a byte.
W_CODING_AGENT_EXTENSION='targets = [(data, "eventTags")] + [(data, "uiTags")]'
check "coding_agent_extension" crates/dpi-coding-agent/tests/fixtures/coding_agent_extension_contract.json "$W_CODING_AGENT_EXTENSION" -p pi-coding-agent --test coding_agent_extension_contract
# The llama client: the recorded `formatBytes` renderings, the normalized and inference URLs, and the
# messages a refused URL throws. Every one of those is an expected value.
W_CODING_AGENT_LLAMA='targets = (
  [(case, "formatted") for case in data["byteCases"]]
  + [(case, "normalized") for case in data["urlCases"]]
  + [(case, "inference") for case in data["urlCases"] if case["inference"] is not None]
  + [(case, "throws") for case in data["refused"] if case["throws"] is not None])'
check "coding_agent_llama"    crates/dpi-coding-agent/tests/fixtures/coding_agent_llama.json "$W_CODING_AGENT_LLAMA" -p pi-coding-agent --test coding_agent_llama
# The session layer: the recorded event sequences of a plain turn and a tool turn, the per-message
# token estimates, and the retry classification. Those are what a wrong port gets wrong first.
W_CODING_AGENT_AGENT_SESSION='targets = (
  [(data["groups"]["plainTurn"], "events")]
  + [(data["groups"]["toolTurn"], "events")]
  + [(data["groups"]["compaction"], "messageTokens")]
  + [(case, "expected") for case in data["groups"]["retryClassification"] if "expected" in case])'
check "coding_agent_agent_session" crates/dpi-coding-agent/tests/fixtures/coding_agent_agent_session.json "$W_CODING_AGENT_AGENT_SESSION" -p pi-coding-agent --test coding_agent_agent_session
# The runtime chain: every initial-model choice, the tool-list corpus, and the service member list.
W_CODING_AGENT_RUNTIME_CHAIN='targets = (
  [(case, "model") for case in data["find_initial_model"] if case.get("model") is not None]
  + [(case, "thinking_level") for case in data["find_initial_model"] if case.get("thinking_level") is not None]
  + [(case, "applied_to_defaults") for case in data["tool_lists"]]
  + [(data["services"], "members")])'
check "coding_agent_runtime_chain" crates/dpi-coding-agent/tests/fixtures/coding_agent_runtime_chain.json "$W_CODING_AGENT_RUNTIME_CHAIN" -p pi-coding-agent --test coding_agent_runtime_chain
# The session store: what a model is shown per case, the conversions per entry kind, the parser's
# skip rules, the id verdicts, and the exact file lines a real store wrote. Every one is an expected
# value; the file lines are corrupted inside a message so the member-order walk is exercised.
W_CODING_AGENT_SESSION_MANAGER='targets = (
  [(case, "projection") for case in data["cases"]]
  + [(case, "contextIds") for case in data["cases"]]
  + [(data["conversion"], key) for key in ("user", "customMessage", "branchSummary", "compaction")]
  + [(data["parser"], "skipsMalformed")]
  + [(case, "valid") for case in data["ids"]]
  + [(store["lines"][0], "cwd") for store in data["stores"] if store["lines"]]
  + [(store["lines"][-1], "timestamp") for store in data["stores"] if store["lines"]])'
W_CODING_AGENT_NESTED_CALLS='targets = (
  [(case, "snapshot") for case in data["cases"]]
  + [(case, "totalUsage") for case in data["cases"]]
  + [(case, "recordedCalls") for case in data["cases"] if "recordedCalls" in case]
  + [(case, "text") for case in data["exports"]]
  + [(data["written"], "text")])'
check "coding_agent_session_manager" crates/dpi-coding-agent/tests/fixtures/coding_agent_session_manager.json "$W_CODING_AGENT_SESSION_MANAGER" -p pi-coding-agent --test coding_agent_session_manager
# The expected values here are lists of `{level, message}` objects. Corrupting the list itself hits the
# corruptor's list branch, which appends a marker; corrupting an entry's "message" is what a test reads,
# so the walker targets the message STRING of a non-empty entry rather than the list.
W_CODING_AGENT_SETTINGS_DIAGNOSTICS='targets = (
  [(entry, "message") for case in data["collect"] for entry in case["diagnostics"]]
  + [(entry, "message") for case in data["deduplicate"] for entry in case["output"]]
  + [(entry, "level") for case in data["collect"] for entry in case["diagnostics"]])'
check "coding_agent_nested_calls" crates/dpi-coding-agent/tests/fixtures/coding_agent_nested_calls.json "$W_CODING_AGENT_NESTED_CALLS" -p pi-coding-agent --test coding_agent_nested_calls
W_CODING_AGENT_COMPACTION='targets = (
  [(case, "result") for case in data["threshold"]]
  + [(case, "computed") for case in data["contextTokens"]]
  + [(case["result"], "tokens") for case in data["estimates"]]
  + [(case["result"], "firstKeptEntryIndex") for case in data["cutPoints"]]
  + [(case, "result") for case in data["turnStarts"] if isinstance(case["result"], int)]
  + [(case, "result") for case in data["failures"] if isinstance(case["result"], str)]
  + [(case, "contextText") for case in data["prompts"]])'
check "coding_agent_settings_diagnostics" crates/dpi-coding-agent/tests/fixtures/coding_agent_settings_diagnostics.json "$W_CODING_AGENT_SETTINGS_DIAGNOSTICS" -p pi-coding-agent --test coding_agent_settings_diagnostics
W_CODING_AGENT_BRANCH_SUMMARY='targets = (
  [(case, "commonAncestorId") for case in data["collection"] if case["commonAncestorId"] is not None]
  + [(case["messages"][0], "text") for case in data["preparation"] if case["messages"]]
  + [(case, "totalTokens") for case in data["preparation"] if case["totalTokens"] > 0]
  + [(case, "contextText") for case in data["prompts"]]
  + [(case, "error") for case in data["results"] if case["error"] is not None]
  + [(data, "emptySummary")])'
check "coding_agent_compaction" crates/dpi-coding-agent/tests/fixtures/coding_agent_compaction.json "$W_CODING_AGENT_COMPACTION" -p pi-coding-agent --test coding_agent_compaction
W_CODING_AGENT_SEMVER='targets = (
  [(case, "result") for case in data["valid"] if case["result"] is not None]
  + [(case, "result") for case in data["validRange"] if case["result"] is not None]
  + [(case["row"], 0) for case in data["satisfies"]]
  + [(case, "result") for case in data["gt"]]
  + [(case, "result") for case in data["maxSatisfying"] if case["result"] is not None])'
check "coding_agent_branch_summary" crates/dpi-coding-agent/tests/fixtures/coding_agent_branch_summary.json "$W_CODING_AGENT_BRANCH_SUMMARY" -p pi-coding-agent --test coding_agent_branch_summary
check "coding_agent_semver" crates/dpi-coding-agent/tests/fixtures/coding_agent_semver.json "$W_CODING_AGENT_SEMVER" -p pi-coding-agent --test coding_agent_semver
# The data layer: each composed provider's merged catalog and auth shape, each refusal's text, each
# configured auth status, each resolved header map, the virtual catalog rule, each branch selection,
# each store's persisted text, and each cache miss. All of those are expected values.
W_CODING_AGENT_DATA_LAYER='targets = (
  [(case, "provider") for case in data["composition"]]
  + [(case, "error") for case in data["refusals"]]
  + [(case, "configError") for case in data["refusals"] if case.get("configError") is not None]
  + [(case, "status") for case in data["configuredAuthStatus"]]
  + [(case, "headers") for case in data["headers"] if case.get("headers") is not None]
  + [(case, "error") for case in data["headers"] if case.get("error") is not None]
  + [(case, "model") for case in data["virtual"] if case.get("model") is not None]
  + [(case, "models") for case in data["virtual"] if case.get("models") is not None]
  + [(case, "streamError") for case in data["virtual"] if case.get("streamError") is not None]
  + [(case, "selection") for case in data["branch"] if case.get("selection") is not None]
  + [(case, "state") for case in data["branch"] if case.get("state") is not None]
  + [(case, "read") for case in data["stores"] if case.get("read") is not None]
  + [(case, "text") for case in data["stores"] if case.get("text") is not None]
  + [(case, "value") for case in data["auth"] if case.get("value") is not None]
  + [(case, "write") for case in data["auth"] if case.get("write") is not None]
  + [(case, "error") for case in data["auth"] if case.get("error") is not None]
  + [(case, "totals") for case in data["cache"]]
  + [(case, "misses") for case in data["cache"]]
  + [(case, "detected") for case in data["cache"] if case.get("detected") is not None])'
check "coding_agent_data_layer" crates/dpi-coding-agent/tests/fixtures/coding_agent_data_layer.json "$W_CODING_AGENT_DATA_LAYER" -p pi-coding-agent --test coding_agent_data_layer

# The events fixture: the projected JSON text of every agent event, the two throwing inputs' messages,
# each severity's rendered line in both colour modes, each transcript's file-operation sets and tags,
# each conversation's serialization, the summarization prompt, the seven schema texts and each
# schema's verdict on every probe document.
W_CODING_AGENT_EVENTS='targets = (
  [(case, "projected") for case in data["events"] if "projected" in case]
  + [(case, "threw") for case in data["events"] if "threw" in case]
  + [(case, "plain") for case in data["diagnostics"]] + [(case, "colored") for case in data["diagnostics"]]
  + [(case, "formatted") for case in data["fileOps"]]
  + [(case, "serialized") for case in data["conversations"]]
  + [(data, "summarizationSystemPrompt")]
  + [(data["schemas"], name) for name in data["schemas"]]
  + [(case, "valid") for case in data["schemaCases"]])'
check "coding_agent_events"  crates/dpi-coding-agent/tests/fixtures/coding_agent_events.json "$W_CODING_AGENT_EVENTS" -p pi-coding-agent --test coding_agent_events

# The session-event wire fixture: every projected object and both throwing inputs.
W_CODING_AGENT_MODES='targets = (
  [(case, "projected") for case in data["jsonEvents"] if "projected" in case]
  + [(case, "threw") for case in data["jsonEvents"] if "threw" in case])'
check "coding_agent_modes" crates/dpi-coding-agent/tests/fixtures/coding_agent_modes.json "$W_CODING_AGENT_MODES" -p pi-coding-agent --test coding_agent_modes

# The extension runner's decisions and the errors it reports, over real scripted extensions.
W_CODING_AGENT_EXTENSION_RUNNER='targets = (
  [(case, "expected") for case in data["cases"]]
  + [(case, "errors") for case in data["cases"] if case["errors"]])'
check "coding_agent_extension_runner" crates/dpi-coding-agent/tests/fixtures/coding_agent_extension_runner.json "$W_CODING_AGENT_EXTENSION_RUNNER" -p pi-coding-agent --test coding_agent_extension_runner

# The configuration fixture: the two schema texts, every settings verdict, every models.json error,
# every config-value resolution and header map, every provider match and sort order, the gateway
# rule, the defaults object, the manifests and the install instructions. Each of those is an expected
# value, so the walker names them all.
W_CODING_AGENT_CONFIG='targets = (
  [(data, "settingsSchema"), (data, "modelSchema"), (data, "radiusMcpUrl")]
  + [(case, "valid") for case in data["settingsCases"]]
  + [(case, "errors") for case in data["settingsCases"] if case["errors"]]
  + [(case, "error") for case in data["modelCases"] if case["error"]]
  + [(case, "providers") for case in data["modelCases"]]
  + [(case, "resolved") for case in data["configValueCases"] if case["resolved"] is not None]
  + [(case, "resolvedUncached") for case in data["configValueCases"] if case["resolvedUncached"] is not None]
  + [(case, "thrown") for case in data["configValueCases"] if case["thrown"] is not None]
  + [(case, "envVarNames") for case in data["configValueCases"]]
  + [(case, "resolved") for case in data["headerCases"] if case["resolved"] is not None]
  + [(case, "matched") for case in data["providerCases"]["matchCases"] if case["matched"]]
  + [(case, "sorted") for case in data["providerCases"]["sortCases"]]
  + [(case, "normalized") for case in data["radiusCases"]]
  + [(case, "resolved") for case in data["radiusGatewayCases"]]
  + [(data["defaults"], "defaultThinkingLevel"), (data["defaults"], "thinkingLevelOptions")]
  + [(data["defaults"], "settings")]
  + [(case, "manifest") for case in data["manifestCases"] if case["manifest"] is not None]
  + [(data["install"], "updateInstruction"), (data["install"], "shareViewerUrl")]
  + [(case, "expanded") for case in data["install"]["tildeCases"]]
  + [(case["step"], "display") for case in data["install"]["stepCases"]])'
check "coding_agent_config"   crates/dpi-coding-agent/tests/fixtures/coding_agent_config.json "$W_CODING_AGENT_CONFIG" -p pi-coding-agent --test coding_agent_config_oracle
# The runtime fixture: the identity JSON, every StringEnum schema, every resolver verdict (the path
# a specifier resolved to, or the message it was refused with), the recorded /proc/self/environ text
# and every recovered environment. The resolved paths and the sandbox pairs are the expected values.
W_CODING_AGENT_RUNTIME='targets = (
  [(data["clientIdentity"], "identity")]
  + [(case, "schema") for case in data["stringEnum"]]
  + [(case, "resolved") for case in data["sourceResolver"]["cases"] if case["resolved"] is not None]
  + [(case, "error") for case in data["sourceResolver"]["cases"] if case["error"] is not None]
  + [(data["sandboxEnv"], "environ")]
  + [(case, "pairs") for case in data["sandboxEnv"]["cases"]])'
check "coding_agent_runtime"  crates/dpi-coding-agent/tests/fixtures/coding_agent_runtime.json "$W_CODING_AGENT_RUNTIME" -p pi-coding-agent --test coding_agent_runtime
# The OS/helper utilities. Expected values live in nine shapes: the two platform spellings of every
# comparison key, the containment and shortening answers, the local-path and shell-path verdicts, the
# normalized and resolved paths, the parsed frontmatter documents, the serialized records, the
# scripted reader outputs, the search texts and distinct names, the fixed messages, the user agents,
# the version lookups and the WSL verdicts.
W_CODING_AGENT_UTIL='targets = (
  [(case, "posixKey") for case in data["comparison"]]
  + [(case, "windowsKey") for case in data["comparison"]]
  + [(case, "posixEqual") for case in data["comparison"]]
  + [(case, "windowsEqual") for case in data["comparison"]]
  + [(case, "posix") for case in data["within"]]
  + [(case, "windows") for case in data["within"]]
  + [(case, "result") for case in data["shorten"]]
  + [(case, "result") for case in data["localPaths"]]
  + [(case, "result") for case in data["windowsShellPaths"]]
  + [(case, "result") for case in data["normalize"]]
  + [(case, "result") for case in data["resolve"]]
  + [(case, "relative") for case in data["cwdRelative"] if case["relative"] is not None]
  + [(case, "display") for case in data["cwdRelative"]]
  + [(case, "body") for case in data["frontmatter"] if case["body"] is not None]
  + [(case, "result") for case in data["stripped"]]
  + [(case, "line") for case in data["records"]]
  + [(case, "lines") for case in data["readers"]]
  + [(case, "text") for case in data["search"]]
  + [(case, "selectorText") for case in data["search"]]
  + [(case, "distinct") for case in data["search"] if case["distinct"] is not None]
  + [(data["messages"], "loginHelp"), (data["messages"], "noModels"), (data["messages"], "noSelection"), (data["messages"], "noKeyUnknown"), (data["messages"], "noKeyNamed")]
  + [(case, "value") for case in data["userAgents"]]
  + [(case, "version") for case in data["versions"] if case["version"] is not None]
  + [(case, "threw") for case in data["versions"] if case["threw"] is not None]
  + [(case, "result") for case in data["wsl"]])'
check "coding_agent_util"     crates/dpi-coding-agent/tests/fixtures/coding_agent_util.json "$W_CODING_AGENT_UTIL" -p pi-coding-agent --test coding_agent_util

# The theme fixture: the token table's own fields, the two schema texts, every validation case's
# verdict and failure list, the token check templates, and the Hugging Face client's recorded answers
# (messages, quantization groups, gates, search mappings and request URLs). Payloads are inputs.
W_CODING_AGENT_THEME='targets = (
  [(case, "slot") for case in data["tokens"]]
  + [(case, "description") for case in data["tokens"]]
  + [(case, "fallback") for case in data["tokens"] if case["fallback"]]
  + [(data["tokenPartitions"], "foreground"), (data["tokenPartitions"], "background")]
  + [(data["tokenPartitions"], "required"), (data["tokenPartitions"], "optional")]
  + [(data["tokenChecks"], "templates")]
  + [(data, "colorValueSchema"), (data, "themeSchema")]
  + [(case, "valid") for case in data["themeCases"]]
  + [(case, "errors") for case in data["themeCases"] if case["errors"]]
  + [(case, "thrown") for case in data["themeCases"] if case["thrown"]]
  + [(case, "thrown") for case in data["huggingFace"]["rateLimitCases"] if case["thrown"]]
  + [(case, "thrown") for case in data["huggingFace"]["retryAfterCases"] if case["thrown"]]
  + [(case, "quantizations") for case in data["huggingFace"]["detailsCases"] if case["quantizations"]]
  + [(case, "thrown") for case in data["huggingFace"]["detailsCases"] if case["thrown"]]
  + [(case, "gated") for case in data["huggingFace"]["detailsCases"] if case["gated"]]
  + [(case, "withError") for case in data["huggingFace"]["failureCases"]]
  + [(case, "withoutError") for case in data["huggingFace"]["failureCases"]]
  + [(case, "thrown") for case in data["huggingFace"]["searchCases"] if case["thrown"]]
  + [(case, "models") for case in data["huggingFace"]["searchCases"] if case["models"]]
  + [(case, "url") for case in data["huggingFace"]["requestCases"] if case["url"]]
  + [(data["huggingFace"], "orderedQuantizations")])'
check "coding_agent_theme"   crates/dpi-coding-agent/tests/fixtures/coding_agent_theme.json "$W_CODING_AGENT_THEME" -p pi-coding-agent --test coding_agent_theme

# The cache warmer: every observation of every scripted run (the status object, its rendering, the
# refresh requests, the decision events, the usage entries and the armed timers), plus the status and
# usage rendering corpora. The rendering is the highest-value target: it folds the decision's four
# figures into one string, so a wrong number changes it.
W_CODING_AGENT_CACHE_WARMER='targets = (
  [(observation, "rendered") for scenario in data["scenarios"] for observation in scenario["observations"]]
  + [(observation["status"], "state") for scenario in data["scenarios"] for observation in scenario["observations"]]
  + [(observation["status"], "nextWarmAt") for scenario in data["scenarios"] for observation in scenario["observations"]]
  + [(observation, "calls") for scenario in data["scenarios"] for observation in scenario["observations"]]
  + [(observation, "armed") for scenario in data["scenarios"] for observation in scenario["observations"]]
  + [(case, "rendered") for case in data["statuses"]]
  + [(case, "rendered") for case in data["usage"]])'
check "coding_agent_cache_warmer" crates/dpi-coding-agent/tests/fixtures/coding_agent_cache_warmer.json "$W_CODING_AGENT_CACHE_WARMER" -p pi-coding-agent --test coding_agent_cache_warmer

# The prompt layer fixture holds three modules' answers. Source info: each synthetic path's source
# and synthetic verdict, both platform spellings of each resource key, each package key, and each
# built info object's members. Slash commands: the table's names and descriptions. The system prompt:
# every case's whole prompt text and ordered section list, a forced prompt's content, each invalid
# section name's message, each section diff, and each skills block's text.
W_CODING_AGENT_SOURCE_INFO='targets = ([(case, "source") for case in data["sourceInfo"]["syntheticSource"] if case["source"] is not None]
  + [(case, "isSynthetic") for case in data["sourceInfo"]["syntheticSource"]]
  + [(case, "posix") for case in data["sourceInfo"]["resourceKeys"]]
  + [(case, "windows") for case in data["sourceInfo"]["resourceKeys"]]
  + [(case, "key") for case in data["sourceInfo"]["packageKeys"]]
  + [(case["info"], "source") for case in data["sourceInfo"]["synthetic"]]
  + [(case["info"], "scope") for case in data["sourceInfo"]["created"]])'
W_CODING_AGENT_SLASH_COMMANDS='targets = ([(case, "description") for case in data["slashCommands"]["commands"]]
  + [(case, "name") for case in data["slashCommands"]["commands"]])'
W_CODING_AGENT_SYSTEM_PROMPT='targets = ([(case, "prompt") for case in data["systemPrompt"]["cases"]]
  + [(case, "sections") for case in data["systemPrompt"]["cases"]]
  + [(case, "prompt") for case in data["systemPrompt"]["forced"]]
  + [(case, "error") for case in data["systemPrompt"]["invalid"]]
  + [(case, "patch") for case in data["systemPrompt"]["diffs"] if case["patch"] is not None]
  + [(case, "text") for case in data["systemPrompt"]["skillPrompt"]])'
check "coding_agent_source_info" crates/dpi-coding-agent/tests/fixtures/coding_agent_prompt.json "$W_CODING_AGENT_SOURCE_INFO" -p pi-coding-agent --test coding_agent_source_info
check "coding_agent_slash_commands" crates/dpi-coding-agent/tests/fixtures/coding_agent_prompt.json "$W_CODING_AGENT_SLASH_COMMANDS" -p pi-coding-agent --test coding_agent_slash_commands
check "coding_agent_system_prompt" crates/dpi-coding-agent/tests/fixtures/coding_agent_prompt.json "$W_CODING_AGENT_SYSTEM_PROMPT" -p pi-coding-agent --test coding_agent_system_prompt
# The keybindings fixture: the schema's verdict on every key id and binding value, the whole resolved
# table per host, the migration's reordered config and flag, and each config file's loaded bindings,
# resolved table and conflicts.
W_CODING_AGENT_KEYBINDINGS='targets = ([(case, "valid") for case in data["keyId"]["cases"]]
  + [(case, "valid") for case in data["keyId"]["values"]]
  + [(case, "entries") for case in data["hosts"]]
  + [(case, "config") for case in data["migrations"]]
  + [(case, "migrated") for case in data["migrations"]]
  + [(case, "effective") for case in data["files"]]
  + [(case, "conflicts") for case in data["files"]])'
check "coding_agent_keybindings" crates/dpi-coding-agent/tests/fixtures/coding_agent_keybindings.json "$W_CODING_AGENT_KEYBINDINGS" -p pi-coding-agent --test coding_agent_keybindings
# The startup migrations: the lines the original prints, the providers it moved, the warnings it
# collected, and every file it left behind with its text and its permission bits. A recorded file's
# path is an input only in the sense that it names the tree; the text and mode are what is compared.
W_CODING_AGENT_MIGRATIONS='targets = (
  [(case, "printed") for case in data["cases"] if case["printed"]]
  + [(case, "authProviders") for case in data["cases"] if case["authProviders"]]
  + [(case, "deprecationWarnings") for case in data["cases"] if case["deprecationWarnings"]]
  + [(entry, "text") for case in data["cases"] for entry in case["agentTree"] if "text" in entry]
  + [(entry, "text") for case in data["cases"] for entry in case["projectTree"] if "text" in entry]
  + [(entry, "mode") for case in data["cases"] for entry in case["agentTree"]])'
check "coding_agent_migrations" crates/dpi-coding-agent/tests/fixtures/coding_agent_migrations.json "$W_CODING_AGENT_MIGRATIONS" -p pi-coding-agent --test coding_agent_migrations
# The HTML session export: the document's hash (the whole template, CSS, bundles and payload), the
# theme declarations by name, the sorted-block hash, and the decoded payload. The declarations are
# compared by name because this port's theme colours are sorted.
W_CODING_AGENT_EXPORT_HTML='targets = (
  [(case, "sha256SortedThemeVars") for case in data["cases"] if case.get("sha256SortedThemeVars")]
  + [(case, "payload") for case in data["cases"] if case.get("payload")]
  + [(case, "themeVars") for case in data["cases"] if case.get("themeVars")]
  + [(case, "error") for case in data["cases"] if case.get("error")])'
# The extension contract: the export table (every declared export with the item that answers for it,
# ported or referenced), and the loader's behaviour - discovery tiers, inline extensions, refusals,
# the pre-bind flag rules and the runtime member list.
W_CODING_AGENT_EXTENSION_TYPES='targets = (
  [(case, "kind") for case in data["typeExports"]])'
check "coding_agent_extension_types" crates/dpi-coding-agent/tests/fixtures/coding_agent_extension_contract.json "$W_CODING_AGENT_EXTENSION_TYPES" -p pi-coding-agent --test coding_agent_extension_types
W_CODING_AGENT_EXTENSION_LOADER='targets = (
  [(case, "tier") for case in data["discovery"]["extensions"]]
  + [(case, "handlers") for case in data["discovery"]["extensions"] if case["handlers"]]
  + [(command, "name") for case in data["discovery"]["extensions"] for command in case["commands"]]
  + [(case, "path") for case in data["discovery"]["errors"]]
  + [(data["discovery"], "tierOrder")]
  + [(data["inline"], "resolvedPath")]
  + [(data["refusals"], "emptyCommandName")]
  + [(data["refusals"], "toolWithArrayParameters")]
  + [(data["flagBeforeBind"], "registered")])'
check "coding_agent_extension_loader" crates/dpi-coding-agent/tests/fixtures/coding_agent_extension_loader.json "$W_CODING_AGENT_EXTENSION_LOADER" -p pi-coding-agent --test coding_agent_extension_loader

# The MCP extension's tools and resources: the tool definitions (raw `$ref`-bearing schemas emitted
# verbatim), the result conversion, the resource calls and the servers section.
W_CODING_AGENT_MCP_TOOLS='targets = (
  [(case, "description") for case in data["toolDefinitions"] if "description" in case]
  + [(case, "inputSchema") for case in data["toolDefinitions"] if "inputSchema" in case]
  + [(case, "exposure") for case in data["exposureMapping"]]
  + [(case, "result") for case in data["convertResult"] if "result" in case]
  + [(case, "result") for case in data["resourceCalls"] if "result" in case]
  + [(case, "section") for case in data["serversSection"] if "section" in case])'
check "coding_agent_mcp_tools" crates/dpi-coding-agent/tests/fixtures/coding_agent_mcp.json "$W_CODING_AGENT_MCP_TOOLS" -p pi-coding-agent --test coding_agent_mcp_tools
check "coding_agent_export_html" crates/dpi-coding-agent/tests/fixtures/coding_agent_export_html.json "$W_CODING_AGENT_EXPORT_HTML" -p pi-coding-agent --test coding_agent_export_html
# The CLI parse: every recorded argv's parsed `Args`, the unknown-flag map, the diagnostics, and the
# help page in both colour levels. The walker targets the expected halves only: a recorded `argv` is an
# input, and flipping one would leave the port self-consistent.
W_CODING_AGENT_CLI_ARGS='targets = (
  [(case["result"], "messages") for case in data["parse"] if case["result"]["messages"]]
  + [(case["result"], "diagnostics") for case in data["parse"] if case["result"]["diagnostics"]]
  + [(case["result"], "unknownFlags") for case in data["parse"] if case["result"]["unknownFlags"]]
  + [(data["help"], "none")]
  + [(data["help"], "colored")]
  + [(case, "valid") for case in data["thinkingLevels"]]
  + [(case, "normalized") for case in data["sessionNames"] if case["normalized"] is not None])'
check "coding_agent_cli_args" crates/dpi-coding-agent/tests/fixtures/coding_agent_cli_args.json "$W_CODING_AGENT_CLI_ARGS" -p pi-coding-agent --test coding_agent_cli_args
# The web-URL pair: each case's normalized `href` and its display fallback. The input is an input.
W_CODING_AGENT_WEB_URL='targets = (
  [(case, "webUrl") for case in data["cases"] if case["webUrl"] is not None]
  + [(case, "displayUrl") for case in data["cases"] if case["webUrl"] is None])'
check "coding_agent_web_url" crates/dpi-coding-agent/tests/fixtures/coding_agent_web_url.json "$W_CODING_AGENT_WEB_URL" -p pi-coding-agent --test coding_agent_web_url
# The resource loaders: every recorded skill and template member (the tree is the input, so it is not a
# target), each diagnostic's message, and each collision's winner. The text functions' results are
# expected values too.
W_CODING_AGENT_RESOURCES='targets = (
  [(skill, "filePath") for group in data["skills"].values() if isinstance(group, dict) for skill in group.get("skills", [])]
  + [(skill, "description") for group in data["skills"].values() if isinstance(group, dict) for skill in group.get("skills", [])]
  + [(entry, "message") for group in data["skills"].values() if isinstance(group, dict) for entry in group.get("diagnostics", [])]
  + [(collision["collision"], "winnerPath") for group in data["skills"].values() if isinstance(group, dict) for collision in group.get("diagnostics", []) if "collision" in collision]
  + [(template, "content") for group in data["templates"].values() if isinstance(group, dict) for template in group.get("templates", [])]
  + [(template, "description") for group in data["templates"].values() if isinstance(group, dict) for template in group.get("templates", [])]
  + [(case, "result") for case in data["templates"]["substituteArgs"]]
  + [(case, "args") for case in data["templates"]["parseCommandArgs"] if case["args"]]
  + [(case, "result") for case in data["templates"]["expand"]]
  + [(case, "text") for case in data["skills"]["prompts"]] )'
check "coding_agent_resources" crates/dpi-coding-agent/tests/fixtures/coding_agent_resources.json "$W_CODING_AGENT_RESOURCES" -p pi-coding-agent --test coding_agent_resources
# The model resolver: each reference's resolution, the scoped-model lists and their diagnostics, each
# CLI answer's model and message, and each initial-model choice. `usable` and the catalog are inputs.
W_CODING_AGENT_MODEL_RESOLVER='targets = (
  [(case["result"], "status") for case in data["references"]]
  + [(case, "model") for case in data["exact"] if case["model"] is not None]
  + [(case, "scopedModels") for case in data["scopes"]]
  + [(case, "diagnostics") for case in data["scopes"] if case["diagnostics"]]
  + [(case, "model") for case in data["cli"] if case["model"] is not None]
  + [(case, "error") for case in data["cli"] if case["error"] is not None]
  + [(case, "warning") for case in data["cli"] if case["warning"] is not None]
  + [(case, "model") for case in data["initial"] if case["model"] is not None]
  + [(case, "thinkingLevel") for case in data["initial"]])'
check "coding_agent_model_resolver" crates/dpi-coding-agent/tests/fixtures/coding_agent_model_resolver.json "$W_CODING_AGENT_MODEL_RESOLVER" -p pi-coding-agent --test coding_agent_model_resolver
# The bash execution component: every recorded frame is an expected value (a list of rendered lines,
# ANSI included), and the raw output a case held is the transcript message's text.
W_CODING_AGENT_BASH_EXECUTION='targets = (
  [(case["frames"], stage) for case in data["cases"] for stage in case["frames"]]
  + [(case, "output") for case in data["cases"] if "output" in case])'
check "coding_agent_bash_execution" crates/dpi-coding-agent/tests/fixtures/coding_agent_bash_execution.json "$W_CODING_AGENT_BASH_EXECUTION" -p pi-coding-agent --test coding_agent_bash_execution

printf '\n%s\n' "$([ "$status" -eq 0 ] && echo 'every oracle compares' || echo 'at least one oracle is vacuous')"
exit "$status"
