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
check "google_generative_ai_oracle" crates/pi-ai/tests/fixtures/google_generative_ai.json "$W_GOOGLE" -p pi-ai --test google_generative_ai_oracle
check "google_vertex_oracle"     crates/pi-ai/tests/fixtures/google_vertex.json     "$W_GOOGLE" -p pi-ai --test google_vertex_oracle
check "ai_pi_messages_oracle"    crates/pi-ai/tests/fixtures/pi_messages.json       "$W_AIPI"         -p pi-ai --test pi_messages_oracle
check "openai_completions_oracle" crates/pi-ai/tests/fixtures/openai_completions.json "$W_OPENAI_COMPLETIONS" -p pi-ai --test openai_completions_oracle
check "openai_responses_oracle"  crates/pi-ai/tests/fixtures/openai_responses.json  "$W_OPENAI_RESPONSES"  -p pi-ai --test openai_responses_oracle
check "anthropic_oracle"       crates/pi-ai/tests/fixtures/anthropic.json     "$W_ANTHROPIC"    -p pi-ai --test anthropic_oracle
# The streaming-JSON fixture: every case carries one `expected`-shaped field per comparison. The
# per-piece steps are what discriminate, so corrupt a step (not only the final snapshot).
W_STREAMING='targets = [(case, "final") for case in data["snapshots"]] + [(case, "steps") for case in data["snapshots"]] + [(case, "results") for case in data["streams"]] + [(case, "repaired") for case in data["jsonParse"]["repaired"]]'
check "streaming_json_oracle"   crates/pi-ai-core/tests/fixtures/streaming_json.json "$W_STREAMING"   -p pi-ai-core --test streaming_json_oracle
check "mcp_oracle"               crates/pi-mcp/tests/fixtures/mcp.json              "$W_MCP"          -p pi-mcp --test mcp_oracle
check "telemetry_oracle"         crates/pi-telemetry/tests/fixtures/telemetry.json  "$W_TELEMETRY"    -p pi-telemetry --test telemetry_oracle
check "chord_oracle"           crates/chord/tests/fixtures/chord_foundation.json   "$W_CHORD"    -p chord --test chord_foundation
check "chord_tracker"        crates/chord/tests/fixtures/chord_tracker.json      "$W_TRACKER"     -p chord --test chord_tracker
check "chord_documents"      crates/chord/tests/fixtures/chord_documents.json    "$W_DOCUMENTS"   -p chord --test chord_documents
check "agent_oracle"             crates/pi-agent/tests/fixtures/agent.json          "$W_AGENT"        -p pi-agent --test agent_oracle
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
check "coding_agent_messages"   crates/pi-coding-agent/tests/fixtures/coding_agent_messages.json "$W_CODING_AGENT_MESSAGES" -p pi-coding-agent --test coding_agent_messages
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
check "coding_agent_leaf"   crates/pi-coding-agent/tests/fixtures/coding_agent_leaf.json "$W_CODING_AGENT_LEAF" -p pi-coding-agent --test coding_agent_leaf
check "coding_agent_mcp"        crates/pi-coding-agent/tests/fixtures/coding_agent_mcp.json "$W_CODING_AGENT_MCP" -p pi-coding-agent --test coding_agent_mcp

# The file-tools fixture: every group is a list of cases and every case records its answer as JSON
# text under `expected`, so one walker covers truncation, the ANSI scanner, the JSON stripper, the
# signature sniffing, the paths, the shell configuration, the output files and the accumulator.
W_CODING_AGENT_TOOLS='targets = [(case, "expected") for group in data.values() if isinstance(group, list) for case in group if isinstance(case, dict) and "expected" in case]'
check "coding_agent_tools"    crates/pi-coding-agent/tests/fixtures/coding_agent_tools.json "$W_CODING_AGENT_TOOLS" -p pi-coding-agent --test coding_agent_tools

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
check "coding_agent_config"   crates/pi-coding-agent/tests/fixtures/coding_agent_config.json "$W_CODING_AGENT_CONFIG" -p pi-coding-agent --test coding_agent_config_oracle

printf '\n%s\n' "$([ "$status" -eq 0 ] && echo 'every oracle compares' || echo 'at least one oracle is vacuous')"
exit "$status"
