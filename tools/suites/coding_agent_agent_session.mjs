// Golden values for the coding agent's session layer.
//
// Every expectation here was recorded by driving the real `AgentSession` from
// `packages/coding-agent/src/core/agent-session.ts` with the suite's faux provider (the same one
// `test/suite/harness.ts` uses). Nothing is hand-written.
//
// Six groups, chosen because each is a decision the port has to make and none is a rendering:
//
//   1. **A plain text turn** - the event sequence, the transcript roles, the message counts.
//   2. **A tool-call turn** - a tool call, its result, and the sequence that interleaves them, so the
//      ordering of `message_end` versus `tool_execution_*` is recorded rather than assumed.
//   3. **Thinking levels** - what a plain model offers, what a reasoning model offers, and what a cycle
//      visits, so `getSupportedThinkingLevels` and `clampThinkingLevel` are compared.
//   4. **The skill-block grammar** - `parseSkillBlock` over a corpus, including the cases that must not
//      parse.
//   5. **Compaction arithmetic** - `estimateProjectedContextTokens` and `shouldCompact` over synthetic
//      transcripts, so the pure decision is compared without a model call.
//   6. **Retry classification** - `isRetryableAssistantError` and `isContextOverflow` over a corpus of
//      provider error texts.
//
// Usage: node tools/gen-golden.mjs coding_agent_agent_session \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_agent_session.json

import { existsSync, mkdtempSync, writeFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";

const REPOSITORY_ROOT = "/home/malachi/pi";

// A source checkout has no `dist/`, so every workspace package resolves to its source entry point. The
// provider catalogues `pi-ai` imports live under `data/` and are gitignored, so those are served an
// empty document.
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

export async function generate() {
const { createHarness } = await import(
	`${REPOSITORY_ROOT}/packages/coding-agent/test/suite/harness.ts`
);
const { parseSkillBlock } = await import(
	`${REPOSITORY_ROOT}/packages/coding-agent/src/core/agent-session.ts`
);
const { estimateProjectedContextTokens, estimateContextTokens, shouldCompact, estimateTokens } =
	await import(`${REPOSITORY_ROOT}/packages/coding-agent/src/core/compaction/index.ts`);
const { buildSessionProjection } = await import(
	`${REPOSITORY_ROOT}/packages/coding-agent/src/core/session-manager.ts`
);
const { isContextOverflow, isRetryableAssistantError, getSupportedThinkingLevels, clampThinkingLevel } =
	await import(`${REPOSITORY_ROOT}/packages/ai/src/compat.ts`);
const { fauxAssistantMessage, fauxToolCall } = await import(
	`${REPOSITORY_ROOT}/packages/ai/src/providers/faux.ts`
);

/** The message roles of a session's transcript, which is what a replay is compared against. */
function roles(messages) {
	return messages.map((message) => message.role);
}

/** The text one transcript entry contributes, joining its text blocks. */
function messageText(message) {
	const content = message.content;
	if (typeof content === "string") return content;
	if (!Array.isArray(content)) return "";
	return content
		.filter((block) => block.type === "text")
		.map((block) => block.text)
		.join("\n");
}

/** Collapses runs of consecutive `message_update` events into one, keeping the order. */
function collapseUpdates(events) {
	const out = [];
	for (const event of events) {
		if (event.type === "message_update" && out.at(-1)?.type === "message_update") continue;
		out.push(event);
	}
	return out;
}

/**
 * One session's observable record.
 *
 * Timestamps, ids and durations are left out on purpose: they are host state, and a fixture that recorded
 * them would never compare. What is recorded is the decision - which events, in what order, with what
 * payloads.
 */
function record(harness) {
	return {
			// Consecutive `message_update`s collapse to one entry: how many deltas a response produces is the
		// faux provider's chunking, not a session rule, and a port whose test provider chunks differently
		// would otherwise fail on a number that means nothing.
		events: collapseUpdates(harness.events).map((event) => ({
			type: event.type,
			...(event.type === "queue_update"
				? { steering: [...event.steering], followUp: [...event.followUp] }
				: {}),
			...(event.type === "thinking_level_changed" ? { level: event.level } : {}),
			...(event.type === "auto_retry_start"
				? { attempt: event.attempt, maxAttempts: event.maxAttempts, delayMs: event.delayMs }
				: {}),
			...(event.type === "auto_retry_end"
				? { success: event.success, attempt: event.attempt }
				: {}),
			...(event.type === "agent_settled" ? { aborted: event.aborted } : {}),
			...(event.type === "agent_end" ? { willRetry: event.willRetry } : {}),
			...(event.type === "compaction_start" || event.type === "compaction_end"
				? { reason: event.reason }
				: {}),
			...(event.type === "tool_execution_start" || event.type === "tool_execution_end"
				? { toolName: event.toolName }
				: {}),
			...(event.type === "message_start" ||
			event.type === "message_end" ||
			event.type === "message_update"
				? { role: event.message.role }
				: {}),
		})),
		roles: roles(harness.session.messages),
		// The text each message contributes, so the transcript's content is compared and not only its
		// shape. A system message's text is the prompt, which the port renders separately, so it is
		// recorded but compared by length only.
		texts: harness.session.messages.map((message) => messageText(message)),
		activeTools: harness.session.getActiveToolNames(),
		callableTools: harness.session.getCallableToolNames(),
		thinkingLevel: harness.session.thinkingLevel,
		availableLevels: harness.session.getAvailableThinkingLevels(),
		supportsThinking: harness.session.supportsThinking(),
		pendingMessageCount: harness.session.pendingMessageCount,
		isIdle: harness.session.isIdle,
		stats: (() => {
			const stats = harness.session.getSessionStats();
			return {
				userMessages: stats.userMessages,
				assistantMessages: stats.assistantMessages,
				toolCalls: stats.toolCalls,
				toolResults: stats.toolResults,
				totalMessages: stats.totalMessages,
			};
		})(),
		lastAssistantText: harness.session.getLastAssistantText() ?? null,
	};
}

const echoTool = {
	name: "echo_tool",
	label: "echo",
	description: "echoes its input",
	parameters: { type: "object", properties: { text: { type: "string" } } },
	execute: async (_id, args) => ({
		content: [{ type: "text", text: `echo:${args.text ?? ""}` }],
		details: {},
	}),
};

const groups = {};

// 1. A plain text turn with no tools at all, so nothing in the record depends on a host's tool set.
{
	const harness = await createHarness({
		settings: { defaultTools: [] },
		initialActiveToolNames: [],
	});
	harness.setResponses([fauxAssistantMessage("hello there")]);
	await harness.session.prompt("hi");
	groups.plainTurn = record(harness);
	harness.cleanup();
}

// 2. A tool-call turn, with the tool registry's three sets.
{
	const harness = await createHarness({
		settings: { defaultTools: [] },
		tools: [echoTool],
		initialActiveToolNames: ["echo_tool"],
	});
	harness.setResponses([
		fauxAssistantMessage([fauxToolCall("echo_tool", { text: "hi" }, { id: "call-1" })], {
			stopReason: "toolUse",
		}),
		fauxAssistantMessage("done"),
	]);
	await harness.session.prompt("use the tool please");
	groups.toolTurn = record(harness);
	harness.cleanup();
}

// 3. Thinking levels, for a plain model and a reasoning one.
{
	const harness = await createHarness({
		settings: { defaultTools: [] },
		initialActiveToolNames: [],
	});
	const plain = {
		model: harness.getModel(),
		levels: harness.session.getAvailableThinkingLevels(),
		supportsThinking: harness.session.supportsThinking(),
		cycle: harness.session.cycleThinkingLevel() ?? null,
	};

	const reasoningHarness = await createHarness({
		settings: { defaultTools: [] },
		initialActiveToolNames: [],
		models: [{ id: "reasoner", name: "reasoner", reasoning: true }],
	});
	const start = reasoningHarness.session.thinkingLevel;
	const visited = [start];
	for (let i = 0; i < 8; i++) {
		const next = reasoningHarness.session.cycleThinkingLevel();
		if (next === undefined) break;
		visited.push(next);
	}
	const reasoning = {
		levels: reasoningHarness.session.getAvailableThinkingLevels(),
		supportsThinking: reasoningHarness.session.supportsThinking(),
		visited,
	};
	const levels = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
	groups.thinking = {
		plain: { levels: plain.levels, supportsThinking: plain.supportsThinking, cycle: plain.cycle },
		reasoning,
		// `clampThinkingLevel` over every level for both models: the degradation rule, level by level.
		clampPlain: levels.map((level) => [level, clampThinkingLevel(harness.getModel(), level)]),
		clampReasoning: levels.map((level) => [
			level,
			clampThinkingLevel(reasoningHarness.getModel(), level),
		]),
	};
	harness.cleanup();
	reasoningHarness.cleanup();
}

// 4. The skill-block grammar.
{
	const corpus = [
		'<skill name="review" location="/s/review.md">\nReferences are relative to /s.\n\nbody\n</skill>',
		'<skill name="review" location="/s/review.md">\nbody\n</skill>\n\nthe docs',
		'<skill name="a" location="b">\nmentions \n</skill> in prose\n</skill>',
		"just a prompt",
		'<skill name="a" location="b">\nunterminated',
		'<skill name="a" location="b">\nbody\n</skill>\n\n   ',
		'<skill name="a" location="b">\nbody\n</skill>\ntrailing without a blank line',
	];
	groups.skillBlocks = corpus.map((text) => ({
		text,
		parsed: parseSkillBlock(text),
	}));
}

// 5. Compaction arithmetic over synthetic transcripts.
{
	const userText = (text) => ({
		role: "user",
		content: [{ type: "text", text }],
		timestamp: 1,
	});
	const assistantText = (text, stopReason = "stop") => ({
		role: "assistant",
		content: [{ type: "text", text }],
		api: "faux",
		provider: "faux",
		model: "faux",
		usage: { input: 100, output: 20, cacheRead: 0, cacheWrite: 0, totalTokens: 120 },
		stopReason,
		timestamp: 2,
	});
	const messages = [userText("x".repeat(400)), assistantText("y".repeat(200)), userText("z".repeat(40))];
	const estimate = estimateContextTokens(messages);
	groups.compaction = {
		// Per-message token estimates, so the port's `estimateMessageTokens` is compared directly.
		messageTokens: messages.map((message) => estimateTokens(message)),
		estimate: {
			tokens: estimate.tokens,
			usageTokens: estimate.usageTokens,
			trailingTokens: estimate.trailingTokens,
			lastUsageIndex: estimate.lastUsageIndex,
		},
		// `shouldCompact` at three distances from the window.
		shouldCompact: [
			[1000, 8192, { enabled: true, reserveTokens: 1000, keepRecentTokens: 100 }],
			[8000, 8192, { enabled: true, reserveTokens: 1000, keepRecentTokens: 100 }],
			[8000, 8192, { enabled: false, reserveTokens: 1000, keepRecentTokens: 100 }],
			[10, 0, { enabled: true, reserveTokens: 1000, keepRecentTokens: 100 }],
		].map(([tokens, window, settings]) => [tokens, window, settings.enabled, shouldCompact(tokens, window, settings)]),
	};
}

// 6. Retry classification over a corpus of provider error texts.
{
	const texts = [
		"503 Service Unavailable",
		"429 Too Many Requests",
		"overloaded_error: Overloaded",
		"connection reset by peer",
		"fetch failed",
		"insufficient_quota: You exceeded your current quota",
		"prompt is too long: 210000 tokens > 200000 maximum",
		"the model output was interrupted",
		"Monthly usage limit reached",
		"Throttling error: Too many tokens",
		"upstream connect error or disconnect/reset before headers",
	];
	groups.retryClassification = texts.map((text) => {
		const message = { ...fauxAssistantMessage("", { stopReason: "error", errorMessage: text }) };
		return {
			text,
			retryable: isRetryableAssistantError(message),
			overflow: isContextOverflow(message),
		};
	});
}

return {
	generatedBy: "tools/suites/coding_agent_agent_session.mjs",
	source: "packages/coding-agent/src/core/agent-session.ts",
	groups,
};
}
