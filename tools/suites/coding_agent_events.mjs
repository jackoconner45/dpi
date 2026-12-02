// Golden values for the coding agent's JSON event projection, its terminal diagnostic renderer, its
// compaction helpers and its pi-ai schema re-exports.
//
// Four groups, each recorded from the real TypeScript:
//
//   1. `events` — `JSON.stringify(toJsonEvent(event))` for every `AgentEvent` variant, and the two
//      cases where it throws. The `message_update` cases cover every `AssistantMessageEvent` kind, so
//      the "drop `partial`, keep `usage`" rule is compared for each of them rather than once.
//   2. `diagnostics` — `writeDiagnosticsToStderr`'s line for each severity, at chalk's colour level 0
//      (no colour) and 1 (ANSI), captured by replacing `console.error`. Level 0 is what a pipe gets
//      and level 1 is what a terminal gets, so both renderings are recorded.
//   3. `compaction` — `createFileOps`/`extractFileOpsFromMessage`/`computeFileLists`/
//      `formatFileOperations` over transcripts, and `serializeConversation` for the shapes whose
//      rendering is a rule: a plain string body, block bodies, tool calls with arguments,
//      a thinking block, a tool result over the truncation limit, and an astral character at the cut.
//   4. `schemas` — `JSON.stringify` of every schema `core/pi-ai-schemas.ts` exports, which is the
//      body a generated artifact would carry.
//
// Usage: node tools/gen-golden.mjs coding_agent_events \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_events.json

import { registerHooks } from "node:module";

// The coding agent's modules import the workspace packages, whose `exports` point at `dist/` - and a
// source checkout has no `dist/`. Each has a `source` condition; this is the same resolution
// `tools/suites/coding_agent_config.mjs` uses. Registered before the dynamic imports below.
registerHooks({
	resolve(specifier, context, nextResolve) {
		const map = {
			"@earendil-works/pi-schema": "packages/schema/src/index.ts",
			"@earendil-works/pi-schema/formats": "packages/schema/src/formats/index.ts",
			"@earendil-works/pi-telemetry": "packages/telemetry/src/index.ts",
			"@earendil-works/pi-ai": "packages/ai/src/index.ts",
			"@earendil-works/pi-agent-core": "packages/agent/src/index.ts",
		};
		if (map[specifier]) {
			return { url: `file:///home/malachi/pi/${map[specifier]}`, shortCircuit: true };
		}
		if (specifier.startsWith("@earendil-works/pi-ai/")) {
			const sub = specifier.slice("@earendil-works/pi-ai/".length);
			return { url: `file:///home/malachi/pi/packages/ai/src/${sub}.ts`, shortCircuit: true };
		}
		return nextResolve(specifier, context);
	},
});

const CODING_AGENT = "/home/malachi/pi/packages/coding-agent/src";

/** A fixed instant, so every recorded timestamp is reproducible. */
const AT = 1731000000000;

/**
 * One assistant message, with the members the projection reads.
 *
 * `usage` is populated on purpose: regression #7911 exists because a projection that dropped the
 * cumulative usage was indistinguishable from one that kept it.
 */
function assistantMessage(content, overrides = {}) {
	// Members in the order `AssistantMessage` declares them, because `JSON.stringify` writes insertion
	// order and the projection passes the message through. A spread would append an override at the
	// end instead, which is what a hand-built object gets wrong: `errorMessage` belongs before
	// `timestamp`.
	const { stopReason = "pending", errorMessage } = overrides;
	return {
		role: "assistant",
		content,
		api: "anthropic-messages",
		provider: "anthropic",
		model: "claude-x",
		usage: {
			input: 12,
			output: 7,
			cacheRead: 4,
			cacheWrite: 0,
			totalTokens: 23,
			cost: { input: 0.000024, output: 0.000042, cacheRead: 0.0000008, cacheWrite: 0, total: 0.0000668 },
		},
		stopReason,
		...(errorMessage === undefined ? {} : { errorMessage }),
		timestamp: AT,
	};
}

const TEXT_BLOCK = { type: "text", text: "hi" };
const THINKING_BLOCK = { type: "thinking", thinking: "hmm" };
const TOOL_CALL_BLOCK = { type: "toolCall", id: "call_1", name: "read", arguments: { path: "a.txt" } };

/** Every `AssistantMessageEvent` kind, as the loop emits it. */
function assistantMessageEvents(partial) {
	return [
		{ type: "start", partial },
		{ type: "text_start", contentIndex: 0, partial },
		{ type: "text_delta", contentIndex: 0, delta: "hi", partial },
		{ type: "text_end", contentIndex: 0, content: "hi", partial },
		{ type: "thinking_start", contentIndex: 0, partial },
		{ type: "thinking_delta", contentIndex: 0, delta: "hmm", partial },
		{ type: "thinking_end", contentIndex: 0, content: "hmm", partial },
		{ type: "toolcall_start", contentIndex: 1, partial },
		{ type: "toolcall_delta", contentIndex: 1, delta: '{"path":', partial },
		{ type: "toolcall_end", contentIndex: 1, toolCall: TOOL_CALL_BLOCK, partial },
		{
			type: "done",
			reason: "toolUse",
			message: { ...partial, stopReason: "toolUse" },
		},
		{
			type: "error",
			reason: "error",
			error: assistantMessage(partial.content, { stopReason: "error", errorMessage: "upstream exploded" }),
		},
	];
}

/** One `AgentEvent`-shaped input per variant, plus the two that cannot be projected. */
function eventCases() {
	const partial = assistantMessage([TEXT_BLOCK, TOOL_CALL_BLOCK]);
	const plain = assistantMessage([TEXT_BLOCK]);
	const user = { role: "user", content: [{ type: "text", text: "hi" }], timestamp: AT };

	const cases = [];
	for (const assistantMessageEvent of assistantMessageEvents(partial)) {
		cases.push({
			name: `update_${assistantMessageEvent.type}`,
			kind: "message_update",
			event: { type: "message_update", message: partial, assistantMessageEvent },
		});
	}

	const toolResult = {
		role: "toolResult",
		toolCallId: "call_1",
		toolName: "read",
		content: [{ type: "text", text: "contents" }],
		isError: false,
		timestamp: AT,
	};

	cases.push(
		{ name: "agent_start", kind: "agent_start", event: { type: "agent_start" } },
		{
			name: "agent_end",
			kind: "agent_end",
			event: { type: "agent_end", messages: [user, plain, toolResult] },
		},
		{ name: "turn_start", kind: "turn_start", event: { type: "turn_start" } },
		{
			name: "turn_end",
			kind: "turn_end",
			event: { type: "turn_end", message: plain, toolResults: [toolResult] },
		},
		{ name: "message_start", kind: "message_start", event: { type: "message_start", message: plain } },
		{ name: "message_end", kind: "message_end", event: { type: "message_end", message: plain } },
		{
			name: "tool_execution_start",
			kind: "tool_execution_start",
			event: {
				type: "tool_execution_start",
				toolCallId: "call_1",
				toolName: "read",
				args: { path: "a.txt", limit: 5 },
			},
		},
		{
			name: "tool_execution_update",
			kind: "tool_execution_update",
			event: {
				type: "tool_execution_update",
				toolCallId: "call_1",
				toolName: "read",
				args: { path: "a.txt" },
				partialResult: { content: [{ type: "text", text: "half" }] },
			},
		},
		{
			name: "tool_execution_end",
			kind: "tool_execution_end",
			event: {
				type: "tool_execution_end",
				toolCallId: "call_1",
				toolName: "read",
				result: { content: [{ type: "text", text: "contents" }] },
				isError: false,
				durationMs: 0,
			},
		},
		// A tool that never ran has no duration, and `JSON.stringify` drops the member rather than
		// writing `null`: that difference is what a consumer reads.
		{
			name: "tool_execution_end_without_duration",
			kind: "tool_execution_end",
			event: {
				type: "tool_execution_end",
				toolCallId: "call_2",
				toolName: "grep",
				result: { content: [{ type: "text", text: "no match" }] },
				isError: true,
			},
		},
		// The two throwing cases: the original states them, so they are recorded as thrown messages.
		{
			name: "update_with_a_user_message",
			kind: "message_update",
			event: {
				type: "message_update",
				message: user,
				assistantMessageEvent: { type: "text_delta", contentIndex: 0, delta: "hi", partial },
			},
		},
		{
			name: "toolcall_start_at_a_text_block",
			kind: "message_update",
			event: {
				type: "message_update",
				message: partial,
				assistantMessageEvent: { type: "toolcall_start", contentIndex: 0, partial },
			},
		},
	);

	// A provider's parsed usage carries `reasoning` (possibly 0) and `cost.totalFromProvider`
	// (possibly false). Both are optional in the type, so a projection that omits them when they are
	// falsy writes an object the original never writes for such a usage.
	const usageWithProviderReport = {
		...partial,
		usage: {
			input: 12,
			output: 5,
			cacheRead: 0,
			cacheWrite: 0,
			reasoning: 0,
			totalTokens: 17,
			cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0, totalFromProvider: false },
		},
	};
	cases.push({
		name: "update_with_a_provider_reported_usage",
		kind: "message_update",
		event: {
			type: "message_update",
			message: usageWithProviderReport,
			assistantMessageEvent: { type: "text_delta", contentIndex: 0, delta: "hi", partial: usageWithProviderReport },
		},
	});

	return cases;
}

/** The conversation shapes whose serialization is a rule. */
function conversationCases() {
	const user = (content) => ({ role: "user", content, timestamp: AT });
	const toolResult = (content) => ({
		role: "toolResult",
		toolCallId: "call_1",
		toolName: "read",
		content,
		isError: false,
		timestamp: AT,
	});
	const assistant = (content) => assistantMessage(content, { stopReason: "toolUse" });

	return [
		{ name: "one_user_turn", messages: [user("hi")] },
		{ name: "block_body_keeps_its_text", messages: [user([TEXT_BLOCK, { type: "image", data: "aGk=", mimeType: "image/png" }, TEXT_BLOCK])] },
		{ name: "an_empty_text_contributes_nothing", messages: [user(""), user([])] },
		{
			name: "tool_call_arguments_are_json",
			messages: [assistant([TOOL_CALL_BLOCK])],
		},
		{
			name: "two_tool_calls_are_semicolon_separated",
			messages: [
				assistant([
					{ type: "text", text: "looking" },
					TOOL_CALL_BLOCK,
					{ type: "toolCall", id: "call_2", name: "grep", arguments: { pattern: "x", "2": 1 } },
				]),
			],
		},
		{ name: "thinking_is_omitted", messages: [assistant([THINKING_BLOCK, TEXT_BLOCK])] },
		{
			name: "a_thinking_only_turn_contributes_nothing",
			messages: [assistant([THINKING_BLOCK])],
		},
		{
			name: "a_tool_result_is_labelled_and_kept",
			messages: [toolResult([{ type: "text", text: "contents" }])],
		},
		{
			name: "an_empty_tool_result_contributes_nothing",
			messages: [toolResult([])],
		},
		{
			name: "a_long_tool_result_is_truncated_at_2000_units",
			messages: [toolResult([{ type: "text", text: "x".repeat(2010) }])],
		},
		{
			name: "the_cut_does_not_split_an_astral_character",
			messages: [toolResult([{ type: "text", text: `${"😀".repeat(1000)}` }])],
		},
		{
			name: "a_system_message_contributes_nothing",
			messages: [
				{ role: "system", content: "prompt", timestamp: AT },
				user("hi"),
			],
		},
	];
}

/** The transcripts whose file-operation tracking is a rule. */
function fileOpCases() {
	const assistant = (content) => assistantMessage(content);
	const call = (name, arguments_) => ({ type: "toolCall", id: `call_${name}`, name, arguments: arguments_ });

	return [
		{ name: "reads_writes_and_edits", messages: [assistant([call("read", { path: "b.txt" }), call("write", { path: "a.txt" }), call("edit", { path: "c.txt" })])] },
		{ name: "a_read_of_a_modified_file_is_modified", messages: [assistant([call("read", { path: "a.txt" })])] },
		{ name: "a_foreign_tool_with_a_path_is_ignored", messages: [assistant([call("bash", { path: "a.txt", command: "ls" })])] },
		{ name: "a_non_string_path_is_ignored", messages: [assistant([call("read", { path: 5 })])] },
		{ name: "a_missing_path_is_ignored", messages: [assistant([call("read", { file: "a.txt" })])] },
		{
			name: "nested_calls_on_a_tool_result_are_recorded",
			messages: [
				{
					role: "toolResult",
					toolCallId: "call_script",
					toolName: "codemode",
					content: [{ type: "text", text: "done" }],
					nestedCalls: {
						calls: [
							{ id: "call_1", name: "write", arguments: { path: "n1.txt" }, status: "ok" },
							{ id: "call_2", name: "read", arguments: { path: "n2.txt" }, status: "ok" },
						],
						complete: true,
					},
					isError: false,
					timestamp: AT,
				},
			],
		},
		{
			name: "an_assistant_turn_is_read_before_its_results",
			messages: [
				assistant([call("edit", { path: "z.txt" })]),
				{
					role: "toolResult",
					toolCallId: "call_edit",
					toolName: "edit",
					content: [],
					nestedCalls: { calls: [{ id: "call_3", name: "read", arguments: { path: "y.txt" }, status: "ok" }], complete: true },
					isError: false,
					timestamp: AT,
				},
			],
		},
		// Unicode ordering: JavaScript's `sort()` compares UTF-16 code units, so an astral character
		// sorts after every BMP character instead of before, which is what a code-point sort would do.
		{ name: "the_lists_are_sorted_by_utf16_unit", messages: [assistant([call("read", { path: "😀.txt" }), call("read", { path: "Z.txt" }), call("read", { path: "a.txt" })])] },
	];
}

/** Documents per schema, chosen to probe every keyword the schema states. */
const SCHEMA_DOCUMENTS = {
	ModelCostSchema: [
		{ input: 1, output: 2, cacheRead: 0, cacheWrite: 0 },
		{ input: 1, output: 2, cacheRead: 0 },
		{ input: 1, output: 2, cacheRead: 0, cacheWrite: 0, tiers: [{ inputTokensAbove: 3, input: 1, output: 2, cacheRead: 0, cacheWrite: 0 }] },
		{ input: 1, output: 2, cacheRead: 0, cacheWrite: 0, tiers: [{ input: 1, output: 2, cacheRead: 0, cacheWrite: 0 }] },
		[],
	],
	PartialModelCostSchema: [{ input: 3 }, {}, { input: "3" }, { tiers: [] }],
	ModelInputLimitsSchema: [
		{ maxRequestBytes: 1024 },
		{ maxRequestBytes: 1.5 },
		{ maxRequestBytes: 0 },
		{ images: { resize: { maxWidth: 100, maxHeight: 100, maxBytes: 1024, jpegQuality: 80 }, maxPerMessage: 2, maxPerRequest: 4 } },
		{ images: { resize: { jpegQuality: 101 } } },
	],
	ModelInputModalitySchema: ["text", "image", "audio", 3],
	ModelPromptCacheSchema: [{ short: 300 }, { short: 0 }, { short: -1 }, {}],
	ModelThinkingLevelSchema: ["off", "minimal", "low", "medium", "high", "xhigh", "max", "none", 3],
	ThinkingLevelMapSchema: [{ off: "none", minimal: null, max: "max" }, { off: 3 }, {}],
};

export async function generate() {
	const { toJsonEvent } = await import(`${CODING_AGENT}/modes/json-event.ts`);
	const { writeDiagnosticsToStderr } = await import(`${CODING_AGENT}/modes/diagnostics-stderr.ts`);
	const compaction = await import(`${CODING_AGENT}/core/compaction/utils.ts`);
	const schemas = await import(`${CODING_AGENT}/core/pi-ai-schemas.ts`);
	const chalk = (
		await import("file:///home/malachi/pi/node_modules/chalk/source/index.js")
	).default;

	// The event projection. `toJsonEvent` throws for two inputs; the message of each throw is
	// recorded rather than the stack, which names line numbers a port cannot reproduce.
	const events = [];
	for (const { name, kind, event } of eventCases()) {
		// `args` is open JSON, whose member order the projection passes through. It is recorded as text
		// as well, because a JSON *parser* in a port may reorder it (serde_json's default map sorts by
		// key); replaying the text is what compares the order rather than the members.
		const record = { name, kind, event };
		if (event.args !== undefined) record.argsJson = JSON.stringify(event.args);
		try {
			record.projected = JSON.stringify(toJsonEvent(event));
		} catch (error) {
			record.threw = error.message;
		}
		events.push(record);
	}

	// The stderr renderer. `console.error` receives one argument, which chalk has already styled;
	// `chalk.level` is set per severity so both a colourless and an ANSI recording exist.
	const diagnostics = [];
	const severities = ["info", "warning", "error"];
	const realConsoleError = console.error;
	const realLevel = chalk.level;
	try {
		for (const type of severities) {
			const record = { type, message: `the ${type} message` };
			for (const level of [0, 1]) {
				chalk.level = level;
				const lines = [];
				console.error = (line) => lines.push(line);
				writeDiagnosticsToStderr([{ type, message: record.message }]);
				if (lines.length !== 1) throw new Error(`expected one line for ${type}, got ${lines.length}`);
				record[level === 0 ? "plain" : "colored"] = lines[0];
			}
			diagnostics.push(record);
		}
	} finally {
		console.error = realConsoleError;
		chalk.level = realLevel;
	}

	// The compaction helpers: one record per transcript, holding both the collected operations and
	// what they render as.
	const fileOps = [];
	for (const { name, messages } of fileOpCases()) {
		const ops = compaction.createFileOps();
		for (const message of messages) compaction.extractFileOpsFromMessage(message, ops);
		const lists = compaction.computeFileLists(ops);
		fileOps.push({
			name,
			messages,
			ops: { read: [...ops.read].sort(), written: [...ops.written].sort(), edited: [...ops.edited].sort() },
			readFiles: lists.readFiles,
			modifiedFiles: lists.modifiedFiles,
			formatted: compaction.formatFileOperations(lists.readFiles, lists.modifiedFiles),
		});
	}

	const conversations = conversationCases().map(({ name, messages }) => ({
		name,
		messages,
		serialized: compaction.serializeConversation(messages),
	}));

	// The schemas. `JSON.stringify` of each is the generated artifact's body, so it is compared as
	// text: a member order or number spelling change is a diff a reader of `models.json` sees.
	const { Compile } = await import("/home/malachi/pi/node_modules/typebox/build/compile/index.mjs");
	const schemaNames = [
		"ModelCostSchema",
		"PartialModelCostSchema",
		"ModelInputLimitsSchema",
		"ModelInputModalitySchema",
		"ModelPromptCacheSchema",
		"ModelThinkingLevelSchema",
		"ThinkingLevelMapSchema",
	];
	const recordedSchemas = {};
	const validators = {};
	for (const schemaName of schemaNames) {
		recordedSchemas[schemaName] = JSON.stringify(schemas[schemaName]);
		validators[schemaName] = Compile(schemas[schemaName]);
	}
	// `ProviderCompatSchema` is pi-ai's 742-line superset; only its shape (an open object) is compared,
	// because `pi-ai-core` models that subtree as an open `JsonObject` and this crate's
	// `model_config.rs` says so. The projection is stated here once and applied to both sides.
	recordedSchemas.ProviderCompatSchema = JSON.stringify({
		type: schemas.ProviderCompatSchema.type,
		additionalProperties: schemas.ProviderCompatSchema.additionalProperties,
	});

	// What each schema accepts, which is where a keyword set that looks right can still be wrong: a
	// required member, a bound, an integer, an enum member, and a document of the wrong type.
	const schemaCases = [];
	for (const schemaName of schemaNames) {
		for (const document of SCHEMA_DOCUMENTS[schemaName] ?? []) {
			schemaCases.push({
				schema: schemaName,
				json: JSON.stringify(document),
				valid: validators[schemaName].Check(document),
			});
		}
	}

	return {
		at: AT,
		events,
		diagnostics,
		fileOps,
		conversations,
		summarizationSystemPrompt: compaction.SUMMARIZATION_SYSTEM_PROMPT,
		schemas: recordedSchemas,
		schemaCases,
	};
}
