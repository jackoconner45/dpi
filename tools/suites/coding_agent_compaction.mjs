// Golden values for compaction's decisions (core/compaction/compaction.ts, the pure half).
//
// The original's `compaction.ts` is 1,106 lines and splits in two: decisions over the transcript (this
// suite) and the provider calls that produce a summary (covered by `coding_agent_compaction_summarize`).
// Only the decision half can be recorded without a model, and it is where the behaviour lives:
//
//   * `shouldCompact` is **strictly greater than**, so a session exactly on the boundary does not
//     compact. A port using `>=` compacts one token early.
//   * A cut never lands on a **tool result**, because a result must follow the call that produced it.
//   * `estimateProjectedContextTokens` **distrusts** a usage figure recorded before a context edit or a
//     compaction, and recomputes the whole transcript instead. A port that always trusted the usage
//     would under-count after every edit and compact too late.
//
// Usage: node tools/gen-golden.mjs coding_agent_compaction \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_compaction.json

import { existsSync, mkdtempSync, writeFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";

const REPOSITORY_ROOT = "/home/malachi/pi";

const PACKAGES = {
	"@earendil-works/pi-ai": `${REPOSITORY_ROOT}/packages/ai/src`,
	"@earendil-works/pi-agent-core": `${REPOSITORY_ROOT}/packages/agent/src`,
	"@earendil-works/pi-schema": `${REPOSITORY_ROOT}/packages/schema/src`,
	"@earendil-works/pi-mcp": `${REPOSITORY_ROOT}/packages/mcp/src`,
	"@earendil-works/pi-telemetry": `${REPOSITORY_ROOT}/packages/telemetry/src`,
	"@earendil-works/pi-tui": `${REPOSITORY_ROOT}/packages/tui/src`,
	"@earendil-works/pi-codemode": `${REPOSITORY_ROOT}/packages/codemode/src`,
};

let emptyJson;
function emptyJsonPath() {
	if (!emptyJson) {
		const dir = mkdtempSync(join(tmpdir(), "pi-empty-json-"));
		emptyJson = join(dir, "empty.json");
		writeFileSync(emptyJson, "{}");
	}
	return emptyJson;
}

function resolveSource(specifier) {
	for (const [name, dir] of Object.entries(PACKAGES)) {
		if (specifier === name) {
			for (const candidate of [`${dir}/index.ts`, `${dir}/index.tsx`]) {
				if (existsSync(candidate)) return candidate;
			}
			continue;
		}
		if (specifier.startsWith(`${name}/`)) {
			const sub = specifier.slice(name.length + 1).replace(/^dist\//, "").replace(/\.js$/, "");
			for (const candidate of [`${dir}/${sub}.ts`, `${dir}/${sub}/index.ts`, `${dir}/${sub}.tsx`]) {
				if (existsSync(candidate)) return candidate;
			}
		}
	}
	return undefined;
}

registerHooks({
	resolve(specifier, context, nextResolve) {
		const found = resolveSource(specifier);
		if (found) return { url: `file://${found}`, shortCircuit: true };
		if (specifier.endsWith(".json") && specifier.includes("/data/")) {
			return { url: `file://${emptyJsonPath()}`, shortCircuit: true };
		}
		return nextResolve(specifier, context);
	},
});

const AT_MS = 1767323045678;

/** A user message of `chars` characters. */
const user = (text) => ({
	role: "user",
	content: [{ type: "text", text }],
	timestamp: AT_MS,
});

/** An assistant message with `chars` characters of text and a usage figure. */
const assistant = (text, usage) => ({
	role: "assistant",
	content: [{ type: "text", text }],
	provider: "anthropic",
	model: "claude-opus-4-7",
	api: "anthropic-messages",
	stopReason: "stop",
	usage,
	timestamp: AT_MS,
});

/** An assistant message with a tool call. */
const assistantWithTool = (name, args, usage) => ({
	role: "assistant",
	content: [{ type: "toolCall", id: "t1", name, arguments: args }],
	provider: "anthropic",
	model: "claude-opus-4-7",
	api: "anthropic-messages",
	stopReason: "toolUse",
	usage,
	timestamp: AT_MS,
});

/** A tool result. */
const toolResult = (text) => ({
	role: "toolResult",
	toolCallId: "t1",
	toolName: "read",
	content: [{ type: "text", text }],
	isError: false,
	timestamp: AT_MS,
});

/** Usage with a native total. */
const usage = (input, output, cacheRead = 0, cacheWrite = 0, totalTokens = 0) => ({
	input,
	output,
	cacheRead,
	cacheWrite,
	totalTokens,
	cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
});

/** A complete usage object, as the crate's `Usage` deserialises it (its `cost` is required). */
const fullUsage = (input, output) => ({
	input,
	output,
	cacheRead: 0,
	cacheWrite: 0,
	totalTokens: 0,
	cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
});

/** A session entry carrying a message. */
const messageEntry = (id, message, parentId = null) => ({
	type: "message",
	id,
	parentId,
	timestamp: new Date(AT_MS).toISOString(),
	message,
});

export async function generate() {
	const compaction = await import(
		`${REPOSITORY_ROOT}/packages/coding-agent/src/core/compaction/compaction.ts`
	);

	// ---------------------------------------------------------------------------------------------
	// The threshold.
	// ---------------------------------------------------------------------------------------------

	const threshold = [];
	for (const [name, tokens, window, settings] of [
		["below", 100_000, 200_000, { enabled: true, reserveTokens: 16_384, keepRecentTokens: 20_000 }],
		["exactly at the boundary", 183_616, 200_000, { enabled: true, reserveTokens: 16_384, keepRecentTokens: 20_000 }],
		["one over", 183_617, 200_000, { enabled: true, reserveTokens: 16_384, keepRecentTokens: 20_000 }],
		["disabled, over", 999_999, 200_000, { enabled: false, reserveTokens: 16_384, keepRecentTokens: 20_000 }],
		["reserve zero, at window", 200_000, 200_000, { enabled: true, reserveTokens: 0, keepRecentTokens: 20_000 }],
		["reserve zero, one under", 199_999, 200_000, { enabled: true, reserveTokens: 0, keepRecentTokens: 20_000 }],
	]) {
		threshold.push({
			name,
			tokens,
			window,
			settings,
			result: compaction.shouldCompact(tokens, window, settings),
		});
	}

	// ---------------------------------------------------------------------------------------------
	// Context tokens: the native total wins only when nonzero.
	// ---------------------------------------------------------------------------------------------

	const contextTokens = [
		// A native total is used.
		{ name: "native total", usage: usage(10, 20, 30, 40, 500), result: 500 },
		// A zero total falls back to the components, which is the `||` the original writes.
		{ name: "zero total falls back", usage: usage(10, 20, 30, 40, 0), result: 100 },
		// Every component nonzero.
		{ name: "components only", usage: usage(1, 2, 3, 4, 0), result: 10 },
		// A total with zero components is still the total.
		{ name: "native total only", usage: usage(0, 0, 0, 0, 777), result: 777 },
	].map((entry) => ({ ...entry, computed: compaction.calculateContextTokens(entry.usage) }));

	// ---------------------------------------------------------------------------------------------
	// Estimate: the usage plus what followed it.
	// ---------------------------------------------------------------------------------------------

	const estimates = [];
	{
		// No usage at all: everything is estimated.
		const messages = [user("x".repeat(400)), user("y".repeat(200))];
		estimates.push({
			name: "no usage",
			messages,
			result: compaction.estimateContextTokens(messages),
		});
	}
	{
		// A usage in the middle: the figure covers up to its message, the rest is estimated.
		const messages = [
			user("x".repeat(400)),
			assistant("y".repeat(400), fullUsage(1000, 500)),
			user("z".repeat(800)),
		];
		estimates.push({
			name: "usage then trailing",
			messages,
			result: compaction.estimateContextTokens(messages),
		});
	}
	{
		// An aborted assistant carries no usable usage, so the estimate falls back.
		const aborted = { ...assistant("y".repeat(400), fullUsage(1000, 500)), stopReason: "aborted" };
		const messages = [user("x".repeat(400)), aborted];
		estimates.push({
			name: "aborted usage is skipped",
			messages,
			result: compaction.estimateContextTokens(messages),
		});
	}
	{
		// An all-zero usage is skipped too.
		const messages = [user("x".repeat(400)), assistant("y".repeat(400), fullUsage(0, 0))];
		estimates.push({
			name: "zero usage is skipped",
			messages,
			result: compaction.estimateContextTokens(messages),
		});
	}
	{
		// An error message is skipped.
		const errored = { ...assistant("y".repeat(40), fullUsage(100, 100)), stopReason: "error" };
		const messages = [user("x".repeat(400)), errored];
		estimates.push({
			name: "error usage is skipped",
			messages,
			result: compaction.estimateContextTokens(messages),
		});
	}

	// ---------------------------------------------------------------------------------------------
	// Cut points.
	// ---------------------------------------------------------------------------------------------

	const cutPoints = [];
	{
		// A simple alternating conversation, budget below everything: the cut lands near the newest.
		const entries = [
			messageEntry("a", user("x".repeat(4000))),
			messageEntry("b", assistant("y".repeat(4000), fullUsage(1000, 500))),
			messageEntry("c", user("z".repeat(4000))),
			messageEntry("d", assistant("w".repeat(4000), fullUsage(1000, 500))),
		];
		cutPoints.push({
			name: "alternating",
			entries,
			keepRecentTokens: 2000,
			result: compaction.findCutPoint(entries, 0, entries.length, 2000),
		});
	}
	{
		// A tool call followed by its result: the cut must not land on the result.
		const entries = [
			messageEntry("a", user("x".repeat(4000))),
			messageEntry("b", assistantWithTool("read", { path: "a.txt" }, fullUsage(1000, 500))),
			messageEntry("c", toolResult("file contents".repeat(100))),
			messageEntry("d", user("z".repeat(100))),
		];
		cutPoints.push({
			name: "never at a tool result",
			entries,
			keepRecentTokens: 500,
			result: compaction.findCutPoint(entries, 0, entries.length, 500),
		});
	}
	{
		// Trailering tool results exceed the budget on their own: the cut keeps their assistant call.
		const entries = [
			messageEntry("a", user("x".repeat(100))),
			messageEntry("b", assistantWithTool("read", { path: "a.txt" }, fullUsage(1000, 500))),
			messageEntry("c", toolResult("huge".repeat(4000))),
		];
		cutPoints.push({
			name: "trailing results exceed budget",
			entries,
			keepRecentTokens: 10,
			result: compaction.findCutPoint(entries, 0, entries.length, 10),
		});
	}
	{
		// A trailing metadata entry (a label) is absorbed by the backwards walk.
		const entries = [
			messageEntry("a", user("x".repeat(4000))),
			messageEntry("b", assistant("y".repeat(4000), fullUsage(1000, 500))),
			{ type: "label", id: "c", parentId: "b", timestamp: new Date(AT_MS).toISOString(), targetId: "b", label: "note" },
		];
		cutPoints.push({
			name: "metadata absorbed",
			entries,
			keepRecentTokens: 500,
			result: compaction.findCutPoint(entries, 0, entries.length, 500),
		});
	}

	// ---------------------------------------------------------------------------------------------
	// Turn starts and split turns.
	// ---------------------------------------------------------------------------------------------

	const turnStarts = [];
	{
		const entries = [
			messageEntry("a", user("x")),
			messageEntry("b", assistant("y", fullUsage(1, 1))),
			messageEntry("c", toolResult("z")),
			messageEntry("d", user("w")),
		];
		for (const index of [1, 2, 3]) {
			turnStarts.push({
				index,
				result: compaction.findTurnStartIndex(entries, index, 0),
			});
		}
	}

	// ---------------------------------------------------------------------------------------------
	// Failure kinds.
	// ---------------------------------------------------------------------------------------------

	const failures = [
		{ name: "error with message", response: { ...assistant("x", fullUsage(1, 1)), stopReason: "error", errorMessage: "boom" }, label: "Summarization" },
		{ name: "error without message", response: { ...assistant("x", fullUsage(1, 1)), stopReason: "error", errorMessage: undefined }, label: "Summarization" },
		{ name: "error with empty message", response: { ...assistant("x", fullUsage(1, 1)), stopReason: "error", errorMessage: "" }, label: "Summarization" },
		{ name: "length", response: { ...assistant("x", fullUsage(1, 1)), stopReason: "length" }, label: "Summarization" },
		{ name: "length with a turn label", response: { ...assistant("x", fullUsage(1, 1)), stopReason: "length" }, label: "Turn prefix summarization" },
		{ name: "a normal stop", response: assistant("x", fullUsage(1, 1)), label: "Summarization" },
		{ name: "a tool use stop", response: { ...assistant("x", fullUsage(1, 1)), stopReason: "toolUse" }, label: "Summarization" },
	].map((entry) => ({ ...entry, result: compaction.getSummarizationFailure(entry.response, entry.label) ?? null }));

	// ---------------------------------------------------------------------------------------------
	// The prompts. These reach the provider, so they are compared whole.
	// ---------------------------------------------------------------------------------------------

	// `generateSummaryWithUsage` builds the prompt inline and is not exported in a testable form, so the
	// prompt is captured by DRIVING the real function with a stub stream: whatever the original sends to
	// the provider is what gets recorded, which is a stronger claim than reading the source's template.
	const prompts = [];
	{
		/** A model whose `reasoning` flag decides whether a thinking level is forwarded. */
		const model = {
			id: "claude-opus-4-7",
			provider: "anthropic",
			api: "anthropic-messages",
			reasoning: true,
		};

		/**
		 * Drives `generateSummaryWithUsage` with a stub stream that records the context it received and
		 * answers a fixed summary.
		 */
		const capture = async (name, messages, previousSummary, customInstructions) => {
			let captured;
			const streamFn = (_model, context, options) => {
				captured = { context, options };
				const result = {
					role: "assistant",
					content: [{ type: "text", text: "THE SUMMARY" }],
					provider: "anthropic",
					model: "claude-opus-4-7",
					stopReason: "stop",
					usage: { input: 7, output: 3, cacheRead: 0, cacheWrite: 0, totalTokens: 10 },
					timestamp: AT_MS,
				};
				return { result: async () => result };
			};
			const answer = await compaction.generateSummaryWithUsage(
				messages,
				model,
				undefined,
				"sk-test",
				undefined,
				undefined,
				customInstructions,
				previousSummary,
				undefined,
				streamFn,
				undefined,
				undefined,
				undefined,
				"session-1",
			);
			return {
				name,
				// The exact text the original sent, which is the contract with the summarizer.
				contextText: JSON.stringify(captured.context),
				// What the caller gets back.
				text: answer.text,
				usage: answer.usage,
				// The options, which decide cache retention and reasoning forwarding.
				options: {
					cacheRetention: captured.options.cacheRetention,
					sessionId: captured.options.sessionId,
					reasoning: captured.options.reasoning ?? null,
					hasApiKey: typeof captured.options.apiKey === "string",
				},
			};
		};

		// The initial prompt, with a conversation.
		prompts.push(
			await capture(
				"initial",
				[user("hello"), assistant("hi there", fullUsage(1, 1))],
				undefined,
				undefined,
			),
		);
		// The update prompt, with a previous summary.
		prompts.push(
			await capture(
				"update",
				[user("more work"), assistant("done", fullUsage(1, 1))],
				"## Goal\nprevious goals",
				undefined,
			),
		);
		// Custom instructions are appended.
		prompts.push(
			await capture(
				"custom instructions",
				[user("hello")],
				undefined,
				"focus on the API",
			),
		);
		// The update prompt AND custom instructions, in that order.
		prompts.push(
			await capture(
				"update and custom",
				[user("hello")],
				"## Goal\nold",
				"focus",
			),
		);
		// A tool call in the conversation is serialized into the text rather than sent as a block.
		prompts.push(
			await capture(
				"with a tool call",
				[user("read it"), assistantWithTool("read", { path: "a.txt" }, fullUsage(1, 1)), toolResult("contents")],
				undefined,
				undefined,
			),
		);
	}

	// The system prompt the summary request carries, recorded so the port's copy is compared rather
	// than trusted.
	const constants = {
		systemPrompt: (await import(
			`${REPOSITORY_ROOT}/packages/coding-agent/src/core/compaction/utils.ts`
		)).SUMMARIZATION_SYSTEM_PROMPT,
	};

	const settings = compaction.DEFAULT_COMPACTION_SETTINGS;

	return {
		generatedBy: "tools/suites/coding_agent_compaction.mjs",
		sources: ["packages/coding-agent/src/core/compaction/compaction.ts"],
		atMs: AT_MS,
		defaultSettings: settings,
		threshold,
		contextTokens,
		estimates,
		cutPoints,
		turnStarts,
		failures,
		prompts,
		constants,
	};
}
