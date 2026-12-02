// Golden values for the runtime helper layer of `@earendil-works/pi-ai`.
//
// Every expectation here comes from calling the real `packages/ai/src/utils/*.ts` modules with Node
// 26, which runs the TypeScript sources directly. Nothing is written from a reading of the code.
//
// Two shapes need a note:
//
//   * `validateToolArguments` returns or throws a value whose *text* the model reads, so each case
//     records `{ ok: true, value }` or `{ ok: false, message }` as JSON text and the Rust side
//     compares the exact string.
//   * `formatUserAgent` reads `process.platform`, `process.arch` and `process.versions`, which the
//     library must not do in Rust (`docs/PLAN.md`: the host owns the environment). Each case
//     therefore carries the `host` it installed while the original ran, and the port takes the same
//     values as an argument. A `host: null` case removes `process`, which is how the original's
//     "browser" branch is reached.
//
// Groups are walked by `tools/verify-oracles.sh` by corrupting each case's `expected` value, so
// every case has exactly one `expected`: the JSON text of the value, or the plain string when the
// expected value is a string.
//
// Usage: node tools/gen-golden.mjs ai_utils crates/dpi-ai-core/tests/fixtures/ai_utils.json

import { registerHooks } from "node:module";

// `utils/validation.ts` imports `@earendil-works/pi-schema`, whose package `exports` point at
// `dist/` - and a source checkout has no `dist/`. Its `exports` also carry a `source` condition, so
// the resolution below is the same one the workspace's own vitest config uses. The hook is
// registered before `validation` is imported, which is why that import is dynamic: a static import
// would be resolved before this module body runs.
registerHooks({
	resolve(specifier, context, nextResolve) {
		if (specifier === "@earendil-works/pi-schema") {
			return { url: "file:///home/malachi/pi/packages/schema/src/index.ts", shortCircuit: true };
		}
		if (specifier === "@earendil-works/pi-schema/formats") {
			return { url: "file:///home/malachi/pi/packages/schema/src/formats/index.ts", shortCircuit: true };
		}
		return nextResolve(specifier, context);
	},
});

const { validateToolArguments, validateToolCall } = await import(
	"file:///home/malachi/pi/packages/ai/src/utils/validation.ts"
);

import {
	collapseSystemMessages,
	createInitialSystemMessage,
	declarationsEqual,
	getCurrentSystemMessage,
	getCurrentSystemPrompt,
	getCurrentTools,
	getDeclaredTools,
	getInitialSystemMessage,
	getToolStateChanges,
	hasNonAdditiveToolChanges,
	hasToolRedefinitions,
	normalizeContext,
	resolveTranscript,
	resolveTranscriptTools,
	toToolDeclaration,
	withoutInitialSystemMessage,
} from "/home/malachi/pi/packages/ai/src/utils/transcript.ts";
import { contentText, getSystemMessageText, ownedSlice, renderSystemMessageUpdate } from "/home/malachi/pi/packages/ai/src/utils/text.ts";
import {
	formatUserAgent,
	getAttributionHeaders,
	getClientVersion,
	getIdentityHeaders,
	getOpenCodeSessionHeaders,
	mergeClientIdentity,
	PI_ATTRIBUTION,
} from "/home/malachi/pi/packages/ai/src/utils/identity.ts";
import { PI_AI_VERSION } from "/home/malachi/pi/packages/ai/src/utils/version.ts";

/** The JSON text of `value`, which is how a structured expectation is recorded. */
const json = (value) => (value === undefined ? "undefined" : JSON.stringify(value));

/** A message, stored as the JSON text the Rust oracle deserialises. */
const message = (value) => JSON.stringify(value);

/** A closed JSON Schema whose every property is required unless `required` lists a subset. */
function schema(properties, required) {
	const names = required ?? Object.keys(properties);
	return {
		type: "object",
		properties,
		...(names.length === 0 ? {} : { required: names }),
		additionalProperties: false,
	};
}

/** A tool declaration, with optional extra members the port must retain verbatim. */
function tool(name, description, parameters, extra) {
	return { name, description, parameters, ...(extra ?? {}) };
}

const stringSchema = schema({ path: { type: "string" } });
const numberSchema = schema({ count: { type: "number" }, label: { type: "string" } }, ["count"]);

const readTool = tool("read", "Read a file", stringSchema);
const writeTool = tool("write", "Write a file", schema({ path: { type: "string" }, text: { type: "string" } }));
const searchTool = tool("search", "Search", schema({ query: { type: "string" } }, []));

/** A one-line system message carrying only tool changes. */
const toolDelta = (toolsAdded, toolsRemoved, timestamp) => ({
	role: "system",
	content: "",
	...(toolsAdded ? { toolsAdded } : {}),
	...(toolsRemoved ? { toolsRemoved } : {}),
	timestamp,
});

const userMessage = (text, timestamp = 1) => ({ role: "user", content: text, timestamp });

const assistantMessage = (content, timestamp = 2) => ({
	role: "assistant",
	content,
	api: "faux",
	provider: "faux",
	model: "faux",
	usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } },
	stopReason: "stop",
	timestamp,
});

const toolResultMessage = (toolCallId, text, timestamp = 3) => ({
	role: "toolResult",
	toolCallId,
	toolName: "read",
	content: [{ type: "text", text }],
	isError: false,
	timestamp,
});

// ---------------------------------------------------------------------------------------------
// transcript.ts: the leading system message and the cases that fold or drop it.
// ---------------------------------------------------------------------------------------------

function initialSystemMessageCases() {
	const cases = [
		["both_absent", undefined, undefined],
		["empty_prompt", "", undefined],
		["empty_tool_list", undefined, []],
		["empty_both", "", []],
		["prompt_only", "be brief", undefined],
		["tools_only", undefined, [readTool]],
		["prompt_and_tools", "be brief", [readTool, writeTool]],
		["prompt_with_empty_tools", "be brief", []],
	];
	// The arguments are recorded as the JSON text of each one, or `undefined` for an absent
	// argument: a JSON `null` would be an argument whose value is null, which is a different call
	// (`systemPrompt: null` is not `systemPrompt: undefined`), and the port would have to guess.
	return cases.map(([name, systemPrompt, tools]) => ({
		name,
		input: {
			systemPrompt: systemPrompt === undefined ? "undefined" : json(systemPrompt),
			tools: tools === undefined ? "undefined" : json(tools),
		},
		expected: json(createInitialSystemMessage(systemPrompt, tools)),
	}));
}

function normalizeContextCases() {
	const cases = [
		["empty", {}],
		["prompt_with_messages", { systemPrompt: "be brief", messages: [userMessage("hi")] }],
		["tools_with_no_messages", { tools: [readTool] }],
		["empty_prompt_and_tools", { systemPrompt: "", tools: [], messages: [userMessage("hi")] }],
		["existing_leading_system_message", { systemPrompt: "be brief", messages: [{ role: "system", content: "old", timestamp: 5 }, userMessage("hi")] }],
		["messages_only", { messages: [userMessage("a"), userMessage("b")] }],
		["first_message_is_a_tool_result", { systemPrompt: "p", messages: [toolResultMessage("c1", "ok")] }],
	];
	// The input is recorded as JSON text, not as a nested object: the fixture is loaded through a
	// JSON parser whose object members are sorted unless the reader keeps order, and a tool's schema
	// key order is part of what `toToolDeclaration` and `declarationsEqual` compare. Recorded as text,
	// the Rust side deserialises in source order.
	return cases.map(([name, input]) => ({
		name,
		input: { context: message({ messages: [], ...input }) },
		expected: json(normalizeContext({ messages: input.messages ?? [], ...(input.systemPrompt === undefined ? {} : { systemPrompt: input.systemPrompt }), ...(input.tools === undefined ? {} : { tools: input.tools }) })),
	}));
}

function getInitialSystemMessageCases() {
	const cases = [
		["no_messages", []],
		["first_is_user", [userMessage("hi")]],
		["leading_system", [{ role: "system", content: "p", timestamp: 0 }, userMessage("hi")]],
		["system_second", [userMessage("hi"), { role: "system", content: "p", timestamp: 0 }]],
		["two_systems", [{ role: "system", content: "a", timestamp: 0 }, { role: "system", content: "b", timestamp: 1 }]],
	];
	return cases.map(([name, messages]) => ({ name, input: { messages: messages.map(message) }, expected: json(getInitialSystemMessage(messages)) }));
}

function withoutInitialSystemMessageCases() {
	const cases = [
		["no_messages", []],
		["first_is_user", [userMessage("hi")]],
		["leading_system", [{ role: "system", content: "p", timestamp: 0 }, userMessage("hi")]],
		["system_second", [userMessage("hi"), { role: "system", content: "p", timestamp: 0 }]],
	];
	return cases.map(([name, messages]) => ({ name, input: { messages: messages.map(message) }, expected: json(withoutInitialSystemMessage(messages)) }));
}

// ---------------------------------------------------------------------------------------------
// transcript.ts: replaying tool and prompt state out of a transcript.
// ---------------------------------------------------------------------------------------------

function currentToolsCases() {
	const renamed = tool("read", "Read a file (v2)", stringSchema);
	const cases = [
		["no_messages", []],
		["no_system_messages", [userMessage("hi"), assistantMessage([{ type: "text", text: "hello" }])]],
		["one_declaration", [toolDelta([readTool, writeTool], undefined, 0), userMessage("hi")]],
		["redeclare_replaces_in_place", [toolDelta([readTool, writeTool], undefined, 0), toolDelta([renamed], undefined, 1)]],
		["remove_then_add", [toolDelta([readTool, writeTool, searchTool], undefined, 0), toolDelta([searchTool], [{ name: "read" }], 1)]],
		["remove_unknown_name", [toolDelta([readTool], undefined, 0), toolDelta(undefined, [{ name: "nope" }], 1)]],
		["same_name_twice_in_one_message", [toolDelta([readTool, renamed], undefined, 0)]],
		["added_and_removed_same_message", [toolDelta([readTool], undefined, 0), toolDelta([searchTool], [{ name: "read" }], 1)]],
		["removal_only_message", [toolDelta([readTool, writeTool], undefined, 0), toolDelta(undefined, [{ name: "write" }], 1)]],
		["extra_members_are_kept", [toolDelta([tool("read", "Read", stringSchema, { executionMode: "sequential" })], undefined, 0)]],
		["empty_tool_changes", [{ role: "system", content: "p", toolsAdded: [], toolsRemoved: [], timestamp: 0 }]],
		["system_messages_between_results", [
			toolDelta([readTool], undefined, 0),
			assistantMessage([{ type: "toolCall", id: "c1", name: "read", arguments: { path: "a" } }]),
			toolResultMessage("c1", "ok"),
			toolDelta([writeTool], [{ name: "read" }], 4),
		]],
	];
	return cases.map(([name, messages]) => ({ name, input: { messages: messages.map(message) }, expected: json(getCurrentTools(messages)) }));
}

function currentSystemMessageCases() {
	const cases = [
		["no_messages", []],
		["no_system_messages", [userMessage("hi")]],
		["one_prompt", [{ role: "system", content: "be brief", timestamp: 10 }]],
		["content_appended", [{ role: "system", content: "base", timestamp: 10 }, userMessage("hi"), { role: "system", content: "more", timestamp: 11 }]],
		["empty_later_content_is_skipped", [{ role: "system", content: "base", timestamp: 10 }, { role: "system", content: "", timestamp: 11 }]],
		["content_blocks_joined", [{ role: "system", content: [{ type: "text", text: "a" }, { type: "text", text: "b" }], timestamp: 10 }]],
		["sections_patched_and_removed", [
			{ role: "system", content: "base", sections: { rules: "be brief", tone: "terse" }, timestamp: 10 },
			{ role: "system", content: "", sections: { tone: null, extra: "added" }, timestamp: 11 },
		]],
		["section_names_are_property_ordered", [
			{ role: "system", content: "", sections: { b: "1", "2": "2", "10": "3", a: "4" }, timestamp: 10 },
		]],
		["tools_carried", [toolDelta([readTool], undefined, 10)]],
		["tools_and_removal", [toolDelta([readTool, writeTool], undefined, 10), toolDelta(undefined, [{ name: "read" }], 11)]],
		["first_timestamp_wins", [toolDelta(undefined, undefined, 7), toolDelta(undefined, undefined, 8), { role: "system", content: "x", timestamp: 9 }]],
		["empty_content_no_tools", [{ role: "system", content: "", timestamp: 4 }]],
		["sections_only", [{ role: "system", content: "", sections: { only: "value" }, timestamp: 4 }]],
	];
	return cases.map(([name, messages]) => ({ name, input: { messages: messages.map(message) }, expected: json(getCurrentSystemMessage(messages)) }));
}

function currentSystemPromptCases() {
	return currentSystemMessageCases().map((testCase) => ({
		name: testCase.name,
		input: testCase.input,
		expected: getCurrentSystemPrompt(testCase.input.messages.map((text) => JSON.parse(text))),
	}));
}

function collapseCases() {
	const cases = [
		["no_messages", []],
		["no_system_messages", [userMessage("hi")]],
		["one_system", [{ role: "system", content: "base", timestamp: 10 }, userMessage("hi")]],
		["two_system_messages", [
			{ role: "system", content: "base", timestamp: 10 },
			userMessage("hi"),
			{ role: "system", content: "more", toolsAdded: [readTool], timestamp: 11 },
			toolResultMessage("c1", "ok"),
		]],
		["system_not_first", [userMessage("hi"), { role: "system", content: "later", timestamp: 11 }]],
	];
	return cases.map(([name, messages]) => ({
		name,
		input: { messages: messages.map(message) },
		expected: json(collapseSystemMessages({ messages })),
	}));
}

function resolveTranscriptCases() {
	const transcript = {
		messages: [
			{ role: "system", content: "base", timestamp: 10 },
			userMessage("hi"),
			{ role: "system", content: "more", timestamp: 11 },
		],
	};
	return ["true", "false", "undefined"].map((flag) => ({
		name: `supports_${flag}`,
		input: { context: json(transcript), supports: flag === "undefined" ? null : flag === "true" },
		expected: json(resolveTranscript(transcript, flag === "undefined" ? undefined : flag === "true")),
	}));
}

// ---------------------------------------------------------------------------------------------
// transcript.ts: tool declarations, equality and state deltas.
// ---------------------------------------------------------------------------------------------

function toToolDeclarationCases() {
	const cases = [
		["plain", readTool],
		["constrained_sampling_false", tool("read", "Read", stringSchema, { constrainedSampling: false })],
		["constrained_sampling_config", tool("read", "Read", stringSchema, { constrainedSampling: { type: "json_schema", strict: "require" } })],
		["extra_members_dropped", tool("read", "Read", stringSchema, { executionMode: "sequential", hidden: true })],
		["schema_property_order_kept", tool("read", "Read", { type: "object", properties: { b: { type: "string" }, "2": { type: "number" }, a: { type: "boolean" } } })],
		["empty_schema", tool("noop", "Does nothing", {})],
		["nested_schema", tool("edit", "Edit", schema({ edits: { type: "array", items: schema({ oldText: { type: "string" }, newText: { type: "string" } }) } }))],
	];
	return cases.map(([name, value]) => ({ name, input: { tool: message(value) }, expected: json(toToolDeclaration(value)) }));
}

function declarationsEqualCases() {
	const pairs = [
		["identical", readTool, readTool],
		["different_name", readTool, tool("read2", "Read a file", stringSchema)],
		["different_description", readTool, tool("read", "Read a file.", stringSchema)],
		["different_schema", readTool, tool("read", "Read a file", schema({ path: { type: "string" }, mode: { type: "string" } }))],
		["schema_key_order_differs", tool("read", "d", { type: "object", properties: { a: { type: "string" }, b: { type: "number" } } }), tool("read", "d", { type: "object", properties: { b: { type: "number" }, a: { type: "string" } } })],
		["extra_members_ignored", readTool, tool("read", "Read a file", stringSchema, { executionMode: "sequential" })],
		["constrained_sampling_differs", tool("read", "Read", stringSchema, { constrainedSampling: false }), tool("read", "Read", stringSchema)],
		["constrained_sampling_equal", tool("read", "Read", stringSchema, { constrainedSampling: { type: "json_schema", strict: "require" } }), tool("read", "Read", stringSchema, { constrainedSampling: { type: "json_schema", strict: "require" } })],
		["schema_undefined_vs_absent_key", tool("read", "d", { type: "object", properties: { a: { type: "string" } } }), tool("read", "d", { type: "object", properties: { a: { type: "string" }, b: undefined } })],
	];
	return pairs.map(([name, left, right]) => ({
		name,
		input: { left: message(left), right: message(right) },
		expected: json(declarationsEqual(left, right)),
	}));
}

function toolStateChangesCases() {
	const renamed = tool("read", "Read a file (v2)", stringSchema);
	const cases = [
		["empty_to_one", [], [readTool]],
		["one_to_empty", [readTool], []],
		["unchanged", [readTool, writeTool], [readTool, writeTool]],
		["reordered_only", [readTool, writeTool], [writeTool, readTool]],
		["definition_changed", [readTool, writeTool], [renamed, writeTool]],
		["renamed_tool", [readTool], [tool("read2", "Read a file", stringSchema)]],
		["added_only", [readTool], [readTool, searchTool]],
		["removed_only", [readTool, searchTool], [searchTool]],
		["extra_members_ignored", [tool("read", "Read", stringSchema, { executionMode: "sequential" })], [readTool]],
		// `previous` is folded into a `Map` first, so a duplicate name means the *last* definition is
		// the one compared - and a definition that differs from it appears on both sides.
		["duplicate_in_previous", [readTool, renamed], [readTool]],
		["everything_changes", [readTool, writeTool], [searchTool]],
		["both_empty", [], []],
	];
	return cases.map(([name, previous, current]) => ({
		name,
		input: { previous: previous.map(message), current: current.map(message) },
		expected: json(getToolStateChanges(previous, current)),
	}));
}

function declaredToolsCases() {
	const renamed = tool("read", "Read a file (v2)", stringSchema);
	const cases = [
		["none", []],
		["one", [toolDelta([readTool, writeTool], undefined, 0)]],
		["redeclaration_keeps_first_position", [toolDelta([readTool, writeTool], undefined, 0), toolDelta([renamed, searchTool], undefined, 1)]],
		["removed_tools_stay_declared", [toolDelta([readTool], undefined, 0), toolDelta(undefined, [{ name: "read" }], 1)]],
	];
	return cases.map(([name, messages]) => ({ name, input: { messages: messages.map(message) }, expected: json(getDeclaredTools(messages)) }));
}

function toolHistoryCases() {
	const renamed = tool("read", "Read a file (v2)", stringSchema);
	const sequences = [
		["no_system_messages", [userMessage("hi")]],
		["additions_only", [toolDelta([readTool], undefined, 0), toolDelta([writeTool], undefined, 1)]],
		["removal", [toolDelta([readTool, writeTool], undefined, 0), toolDelta(undefined, [{ name: "read" }], 1)]],
		["redeclaration", [toolDelta([readTool], undefined, 0), toolDelta([renamed], undefined, 1)]],
		["redeclaration_after_removal", [toolDelta([readTool], undefined, 0), toolDelta(undefined, [{ name: "read" }], 1), toolDelta([readTool], undefined, 2)]],
		["identical_redeclaration", [toolDelta([readTool], undefined, 0), toolDelta([readTool], undefined, 1)]],
		["removal_then_later_addition", [toolDelta([readTool], undefined, 0), toolDelta(undefined, [{ name: "read" }], 1), userMessage("hi"), toolDelta([searchTool], undefined, 3)]],
	];
	return sequences.map(([name, messages]) => ({
		name,
		input: { messages: messages.map(message) },
		expected: json({ redefinitions: hasToolRedefinitions(messages), nonAdditive: hasNonAdditiveToolChanges(messages) }),
	}));
}

function resolveTranscriptToolsCases() {
	const renamed = tool("read", "Read a file (v2)", stringSchema);
	const transcripts = [
		["no_messages", []],
		["leading_only", [toolDelta([readTool], undefined, 0)]],
		["leading_and_later_addition", [toolDelta([readTool], undefined, 0), userMessage("hi"), toolDelta([writeTool], undefined, 2)]],
		["later_removal", [toolDelta([readTool, writeTool], undefined, 0), userMessage("hi"), toolDelta(undefined, [{ name: "read" }], 2)]],
		["later_redeclaration", [toolDelta([readTool], undefined, 0), userMessage("hi"), toolDelta([renamed], undefined, 2)]],
		["no_leading_system_message", [userMessage("hi"), toolDelta([writeTool], undefined, 2)]],
		["two_leading_tool_messages", [toolDelta([readTool], undefined, 0), toolDelta([writeTool], undefined, 1), userMessage("hi")]],
	];
	const cases = [];
	for (const [name, messages] of transcripts) {
		for (const support of ["none", "additions", "changes"]) {
			cases.push({
				name: `${name}_${support}`,
				input: { messages: messages.map(message), support },
				expected: json(resolveTranscriptTools(messages, support)),
			});
		}
	}
	return cases;
}

// ---------------------------------------------------------------------------------------------
// validation.ts: success, coercion and every error shape.
// ---------------------------------------------------------------------------------------------

function validationCases() {
	const nested = schema({
		edits: {
			type: "array",
			items: schema({ oldText: { type: "string" }, newText: { type: "string" }, replaceAll: { type: "boolean" } }, ["oldText", "newText"]),
		},
	});
	const union = schema({ value: { anyOf: [{ type: "string" }, { type: "number" }] } });
	const cases = [
		["valid", readTool, { path: "src/main.rs" }],
		["coerced_number", tool("count", "d", numberSchema), { count: "42" }],
		["coerced_boolean", tool("flag", "d", schema({ on: { type: "boolean" } })), { on: "true" }],
		["single_value_for_array", tool("list", "d", schema({ items: { type: "array", items: { type: "string" } } })), { items: "one" }],
		["null_for_optional", tool("opt", "d", schema({ maybe: { type: "string" } }, [])), { maybe: null }],
		["missing_required", readTool, {}],
		["wrong_type", tool("count", "d", numberSchema), { count: "many" }],
		["extra_property", readTool, { path: "a", mode: "rw" }],
		["nested_missing", tool("edit", "d", nested), { edits: [{ oldText: "a" }] }],
		["nested_wrong_type", tool("edit", "d", nested), { edits: [{ oldText: 5, newText: "b" }] }],
		["nested_extra_property", tool("edit", "d", nested), { edits: [{ oldText: "a", newText: "b", flags: "g" }] }],
		["union_no_match", tool("u", "d", union), { value: true }],
		["union_match", tool("u", "d", union), { value: 3 }],
		["enum_miss", tool("e", "d", schema({ mode: { enum: ["read", "write"] } })), { mode: "exec" }],
		["format_miss", tool("e", "d", schema({ email: { type: "string", format: "email" } })), { email: "not-an-email" }],
		["format_hit", tool("e", "d", schema({ email: { type: "string", format: "email" } })), { email: "a@b.co" }],
		["minimum", tool("m", "d", schema({ n: { type: "number", minimum: 5 } })), { n: 1 }],
		["min_properties", tool("m", "d", { type: "object", minProperties: 2 }), {}],
		["dangling_ref", tool("r", "d", { type: "object", properties: { a: { $ref: "#/$defs/missing" } }, additionalProperties: false }), { a: 1 }],
		["arguments_error", readTool, { path: "a" }, "Expected an object, got \"not json\""],
		["arguments_error_takes_precedence", readTool, { path: "a" }, "boom"],
		["root_is_not_an_object", tool("o", "d", { type: "object" }), { a: 1 }],
		["array_root_with_object_arguments", tool("a", "d", { type: "array", items: { type: "number" } }), { a: 1 }],
		["bare_true_schema", tool("t", "d", {}), { anything: [1, 2] }],
		["empty_arguments", tool("opt", "d", schema({}, [])), {}],
	];
	return cases.map(([name, definition, args, argumentsError]) => {
		const call = { type: "toolCall", id: "call_1", name: definition.name, arguments: args, ...(argumentsError === undefined ? {} : { argumentsError }) };
		let expected;
		try {
			expected = { ok: true, value: validateToolArguments(definition, call) };
		} catch (error) {
			expected = { ok: false, message: error.message };
		}
		return { name, input: { tool: message(definition), call: message(call) }, expected: json(expected) };
	});
}

function validateToolCallCases() {
	const tools = [readTool, writeTool];
	const cases = [
		["found", tools, { type: "toolCall", id: "c1", name: "read", arguments: { path: "a" } }],
		["not_found", tools, { type: "toolCall", id: "c1", name: "nope", arguments: {} }],
		["no_tools", [], { type: "toolCall", id: "c1", name: "read", arguments: { path: "a" } }],
		["invalid_for_found_tool", tools, { type: "toolCall", id: "c1", name: "read", arguments: {} }],
	];
	return cases.map(([name, definitions, call]) => {
		let expected;
		try {
			expected = { ok: true, value: validateToolCall(definitions, call) };
		} catch (error) {
			expected = { ok: false, message: error.message };
		}
		return { name, input: { tools: definitions.map(message), call: message(call) }, expected: json(expected) };
	});
}

// ---------------------------------------------------------------------------------------------
// identity.ts: merging, version, user agent and attribution headers.
// ---------------------------------------------------------------------------------------------

function mergeClientIdentityCases() {
	const cases = [
		["no_sources", []],
		["one_undefined", [null]],
		["two_undefined", [null, null]],
		["empty_object_source", [{}]],
		["user_agent_only", [{ userAgent: "short" }]],
		["custom_user_agent", [{ userAgent: { custom: "my-app/1" } }]],
		["version_only", [{ version: "9.9.9" }]],
		["attribution_only", [{ attribution: PI_ATTRIBUTION }]],
		["attribution_null", [{ attribution: null }]],
		["later_wins", [{ version: "1.0.0", userAgent: "short" }, { version: "2.0.0" }]],
		["partial_override_keeps_rest", [{ version: "1.0.0", userAgent: "short", attribution: PI_ATTRIBUTION }, { userAgent: "detailed" }]],
		["null_attribution_turns_off", [{ attribution: PI_ATTRIBUTION, version: "1.0.0" }, { attribution: null }]],
		["undefined_fields_are_skipped", [{ version: "1.0.0" }, { version: undefined, userAgent: "short" }]],
		["three_sources", [{ version: "a" }, { attribution: { name: "x", url: "https://x.dev" } }, { userAgent: { custom: "c" } }]],
		["later_empty_object_keeps_previous", [{ version: "1.0.0" }, {}]],
		["empty_then_value", [{}, { version: "2.0.0" }]],
	];
	return cases.map(([name, sources]) => ({
		name,
		input: { sources: sources.map((source) => (source === null ? null : message(source))) },
		expected: json(mergeClientIdentity(...sources.map((source) => (source === null ? undefined : source)))),
	}));
}

function clientVersionCases() {
	const cases = [
		["absent_identity", null],
		["absent_version", {}],
		["explicit_version", { version: "3.2.1" }],
		["empty_version", { version: "" }],
	];
	return cases.map(([name, identity]) => ({
		name,
		input: { identity: identity === null ? null : message(identity) },
		expected: getClientVersion(identity ?? undefined),
	}));
}

/**
 * Runs `body` with `globalThis.process` replaced, which is how the original's runtime branch is
 * reached without depending on the recorder's own Node version.
 */
function withProcess(host, body) {
	const original = globalThis.process;
	try {
		if (host === null) {
			// `typeof process === "undefined"` is what the original checks, and a global set to
			// `undefined` is indistinguishable from one that never existed.
			globalThis.process = undefined;
		} else {
			globalThis.process = {
				version: host.version ?? "v26.0.0",
				platform: host.platform,
				arch: host.arch,
				versions: host.versions ?? {},
			};
		}
		return body();
	} finally {
		globalThis.process = original;
	}
}

function userAgentCases() {
	const hosts = [
		["node", { platform: "linux", arch: "x64", version: "v26.7.0", versions: { node: "26.7.0" } }],
		["bun", { platform: "darwin", arch: "arm64", version: "v22.1.0", versions: { bun: "1.2.3", node: "22.1.0" } }],
		["browser", null],
		["node_without_version", { platform: "win32", arch: "ia32", version: "v0.0.0", versions: {} }],
	];
	const identities = [
		["default", null],
		["short", { userAgent: "short" }],
		["detailed", { userAgent: "detailed" }],
		["custom", { userAgent: { custom: "my-app/1" } }],
		["versioned", { version: "0.9.0" }],
		["versioned_short", { version: "0.9.0", userAgent: "short" }],
		["empty_version", { version: "" }],
	];
	const cases = [];
	for (const [hostName, host] of hosts) {
		for (const [identityName, identity] of identities) {
			cases.push({
				name: `${hostName}_${identityName}`,
				input: { identity: identity === null ? null : message(identity), host },
				expected: withProcess(host, () => formatUserAgent(identity ?? undefined)),
			});
		}
	}
	return cases;
}

function attributionTargets() {
	return [
		["openrouter_provider", { provider: "openrouter", baseUrl: "https://openrouter.ai/api/v1" }],
		["openrouter_by_url", { provider: "custom", baseUrl: "https://openrouter.ai/api/v1" }],
		["openrouter_url_substring", { provider: "custom", baseUrl: "https://proxy.dev/openrouter.ai/v1" }],
		["openrouter_uppercase_host", { provider: "custom", baseUrl: "https://OPENROUTER.AI/api" }],
		["nvidia_provider", { provider: "nvidia", baseUrl: "https://ai.api.nvidia.com/v1" }],
		["nvidia_by_host", { provider: "custom", baseUrl: "https://integrate.api.nvidia.com/v1" }],
		["nvidia_with_port", { provider: "custom", baseUrl: "https://integrate.api.nvidia.com:443/v1" }],
		["nvidia_subdomain", { provider: "custom", baseUrl: "https://x.integrate.api.nvidia.com/v1" }],
		["opencode_provider", { provider: "opencode", baseUrl: "https://api.opencode.ai/v1" }],
		["opencode_go_provider", { provider: "opencode-go", baseUrl: "https://api.opencode.ai/v1" }],
		["opencode_by_host", { provider: "custom", baseUrl: "https://opencode.ai/v1" }],
		["invalid_url", { provider: "custom", baseUrl: "not a url" }],
		["other_provider", { provider: "anthropic", baseUrl: "https://api.anthropic.com" }],
	];
}

function attributionHeaderCases() {
	const attributions = [
		["pi", PI_ATTRIBUTION],
		["no_categories", { name: "pi", url: "https://pi.dev" }],
		["empty_categories", { name: "pi", url: "https://pi.dev", categories: [] }],
		["many_categories", { name: "pi", url: "https://pi.dev", categories: ["cli-agent", "devtool"] }],
		["lowercase_name", { name: "myapp", url: "https://myapp.dev" }],
		["empty_name", { name: "", url: "https://x.dev" }],
		["non_ascii_name", { name: "π-app", url: "https://x.dev" }],
		["already_capitalised", { name: "Pi", url: "https://pi.dev" }],
	];
	const cases = [];
	for (const [targetName, target] of attributionTargets()) {
		for (const [attributionName, attribution] of attributions) {
			cases.push({
				name: `${targetName}_${attributionName}`,
				input: { target: message(target), identity: message({ attribution }) },
				expected: json(getAttributionHeaders(target, { attribution })),
			});
		}
	}
	cases.push(
		{ name: "no_identity", input: { target: message(attributionTargets()[0][1]), identity: null }, expected: json(getAttributionHeaders(attributionTargets()[0][1], undefined)) },
		{ name: "identity_without_attribution", input: { target: message(attributionTargets()[0][1]), identity: message({ version: "1.0.0" }) }, expected: json(getAttributionHeaders(attributionTargets()[0][1], { version: "1.0.0" })) },
		{ name: "null_attribution", input: { target: message(attributionTargets()[0][1]), identity: message({ attribution: null }) }, expected: json(getAttributionHeaders(attributionTargets()[0][1], { attribution: null })) },
	);
	return cases;
}

function identityHeaderCases() {
	const cases = [];
	for (const [targetName, target] of attributionTargets()) {
		for (const identity of [null, { attribution: PI_ATTRIBUTION }, { userAgent: "short", attribution: PI_ATTRIBUTION }, { userAgent: { custom: "c" }, version: "5.0.0" }]) {
			const host = { platform: "linux", arch: "x64", version: "v26.7.0", versions: { node: "26.7.0" } };
			cases.push({
				name: `${targetName}_${identity === null ? "none" : json(identity).replace(/[^a-z0-9]+/gi, "_")}`,
				input: { target: message(target), identity: identity === null ? null : message(identity), host },
				expected: json(withProcess(host, () => getIdentityHeaders(target, identity ?? undefined))),
			});
		}
	}
	return cases;
}

function openCodeSessionHeaderCases() {
	const cases = [
		["opencode_provider_with_session", { provider: "opencode", baseUrl: "https://api.opencode.ai/v1" }, "sess-1"],
		["opencode_provider_without_session", { provider: "opencode", baseUrl: "https://api.opencode.ai/v1" }, null],
		["opencode_by_host_with_session", { provider: "custom", baseUrl: "https://opencode.ai/v1" }, "sess-2"],
		["other_provider_with_session", { provider: "anthropic", baseUrl: "https://api.anthropic.com" }, "sess-3"],
		["empty_session", { provider: "opencode", baseUrl: "https://opencode.ai" }, ""],
	];
	return cases.map(([name, target, sessionId]) => ({
		name,
		input: { target: message(target), sessionId },
		expected: json(getOpenCodeSessionHeaders(target, sessionId ?? undefined)),
	}));
}

// ---------------------------------------------------------------------------------------------
// text.ts and version.ts.
// ---------------------------------------------------------------------------------------------

function contentTextCases() {
	const cases = [
		["string", "plain text", undefined],
		["empty_string", "", undefined],
		["blocks", [{ type: "text", text: "a" }, { type: "image", data: "QQ==", mimeType: "image/png" }, { type: "text", text: "b" }], undefined],
		["blocks_with_custom_separator", [{ type: "text", text: "a" }, { type: "text", text: "b" }], "\n\n"],
		["no_text_blocks", [{ type: "image", data: "QQ==", mimeType: "image/png" }], undefined],
		["empty_blocks", [], undefined],
		["single_empty_text_block", [{ type: "text", text: "" }], undefined],
	];
	return cases.map(([name, content, separator]) => ({
		name,
		input: { content: typeof content === "string" ? content : content.map(message), separator: separator ?? null },
		expected: contentText(content, separator),
	}));
}

function systemMessageTextCases() {
	const cases = [
		["content_only", { role: "system", content: "base", timestamp: 0 }],
		["content_and_sections", { role: "system", content: "base", sections: { rules: "be brief", tone: "terse" }, timestamp: 0 }],
		["null_section_skipped", { role: "system", content: "base", sections: { gone: null, kept: "x" }, timestamp: 0 }],
		["empty_everything", { role: "system", content: "", timestamp: 0 }],
		["empty_content_with_section", { role: "system", content: "", sections: { only: "value" }, timestamp: 0 }],
		["empty_section_value", { role: "system", content: "base", sections: { blank: "" }, timestamp: 0 }],
		["blocks", { role: "system", content: [{ type: "text", text: "a" }, { type: "text", text: "b" }], timestamp: 0 }],
	];
	return cases.map(([name, value]) => ({ name, input: { message: message(value) }, expected: getSystemMessageText(value) }));
}

function renderSystemMessageUpdateCases() {
	const cases = [
		["content_only", { role: "system", content: "more", timestamp: 0 }],
		["empty", { role: "system", content: "", timestamp: 0 }],
		["sections", { role: "system", content: "", sections: { rules: "be brief", gone: null }, timestamp: 0 }],
		["content_and_sections", { role: "system", content: "more", sections: { tone: "terse" }, timestamp: 0 }],
		["empty_section_value", { role: "system", content: "", sections: { blank: "" }, timestamp: 0 }],
	];
	return cases.map(([name, value]) => ({ name, input: { message: message(value) }, expected: renderSystemMessageUpdate(value) }));
}

function ownedSliceCases() {
	const cases = [
		["ascii", "hello world", 0, 5],
		["ascii_without_end", "hello world", 6, null],
		["end_beyond_length", "hello", 0, 99],
		["start_at_end", "hello", 5, null],
		["multibyte", "héllo wörld", 1, 6],
		["cjk", "日本語テキスト", 2, 5],
		["empty_slice", "hello", 2, 2],
		["empty_text", "", 0, null],
	];
	return cases.map(([name, text, start, end]) => ({
		name,
		input: { text, start, end: end ?? null },
		expected: end === null ? ownedSlice(text, start) : ownedSlice(text, start, end),
	}));
}

export async function generate() {
	return {
		version: [{ name: "package_version", input: {}, expected: PI_AI_VERSION }],
		initialSystemMessage: initialSystemMessageCases(),
		normalizeContext: normalizeContextCases(),
		getInitialSystemMessage: getInitialSystemMessageCases(),
		withoutInitialSystemMessage: withoutInitialSystemMessageCases(),
		currentTools: currentToolsCases(),
		currentSystemMessage: currentSystemMessageCases(),
		currentSystemPrompt: currentSystemPromptCases(),
		collapseSystemMessages: collapseCases(),
		resolveTranscript: resolveTranscriptCases(),
		toToolDeclaration: toToolDeclarationCases(),
		declarationsEqual: declarationsEqualCases(),
		toolStateChanges: toolStateChangesCases(),
		declaredTools: declaredToolsCases(),
		toolHistory: toolHistoryCases(),
		resolveTranscriptTools: resolveTranscriptToolsCases(),
		validation: validationCases(),
		validateToolCall: validateToolCallCases(),
		mergeClientIdentity: mergeClientIdentityCases(),
		clientVersion: clientVersionCases(),
		userAgent: userAgentCases(),
		attributionHeaders: attributionHeaderCases(),
		identityHeaders: identityHeaderCases(),
		openCodeSessionHeaders: openCodeSessionHeaderCases(),
		contentText: contentTextCases(),
		systemMessageText: systemMessageTextCases(),
		renderSystemMessageUpdate: renderSystemMessageUpdateCases(),
		ownedSlice: ownedSliceCases(),
	};
}
