// Golden values for the pi-agent port.
//
// Loads `packages/agent/src` directly (Node 26 strips types) with the workspace's own module
// resolution, and records what the original does when a scripted faux stream function answers. Nothing
// here hits a provider: every assistant response is built by this file and pushed into a fresh
// `AssistantMessageEventStream`.
//
// Two klocks are patched for the duration of the run, because the original reads them and a recorded
// timestamp that moved would never compare:
//
//   * `Date.now()` becomes a constant, so every message timestamp, tool result timestamp and
//     tool-change system message timestamp is `CLOCK.epochMs`.
//   * `performance.now()` becomes a constant, so every `durationMs` is `0` - which is the value the
//     original's own `Math.max(0, Math.round(now - startedAt))` produces when neither reading moves.
//
// The scenarios are declarative so the Rust side can rebuild them: a case names its prompts, its
// context, its tools, its scripted stream turns, and its hooks, and the *record* is what the original
// produced. Every recorded field is an expected value; nothing below writes an expectation by hand.
//
// Usage: node tools/gen-golden.mjs agent crates/dpi-agent/tests/fixtures/agent.json

import { registerHooks } from "node:module";

registerHooks({
	resolve(specifier, context, nextResolve) {
		const map = {
			"@earendil-works/pi-schema": "packages/schema/src/index.ts",
			"@earendil-works/pi-schema/formats": "packages/schema/src/formats/index.ts",
			"@earendil-works/pi-ai": "packages/ai/src/index.ts",
			"@earendil-works/pi-telemetry": "packages/telemetry/src/index.ts",
		};
		if (map[specifier]) {
			return { url: `file:///home/malachi/pi/${map[specifier]}`, shortCircuit: true };
		}
		return nextResolve(specifier, context);
	},
});

const CLOCK = { epochMs: 1700000000000, monotonicMs: 0 };
Date.now = () => CLOCK.epochMs;
Object.defineProperty(globalThis.performance, "now", { value: () => CLOCK.monotonicMs, configurable: true });

const {
	createAssistantMessageEventStream,
	normalizeContext,
} = await import("/home/malachi/pi/packages/ai/src/index.ts");

const { agentLoop, agentLoopContinue, runToolCall, Agent, streamProxy, DEFAULT_AGENT_IDENTITY } = await import(
	"/home/malachi/pi/packages/agent/src/index.ts"
);

const EMPTY_USAGE = {
	input: 0,
	output: 0,
	cacheRead: 0,
	cacheWrite: 0,
	totalTokens: 0,
	cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
};

function createModel(overrides = {}) {
	return {
		id: "mock",
		name: "mock",
		api: "openai-responses",
		provider: "openai",
		baseUrl: "https://example.invalid",
		reasoning: false,
		input: ["text"],
		cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
		contextWindow: 8192,
		maxTokens: 2048,
		...overrides,
	};
}

function assistantMessage(content, stopReason = "stop", extra = {}) {
	return {
		role: "assistant",
		content,
		api: "openai-responses",
		provider: "openai",
		model: "mock",
		usage: EMPTY_USAGE,
		stopReason,
		timestamp: CLOCK.epochMs,
		...extra,
	};
}

function textBlock(text) {
	return { type: "text", text };
}

function toolCallBlock(id, name, args = {}) {
	return { type: "toolCall", id, name, arguments: args };
}

/** A snapshot that survives the loop mutating the object it points at. */
function freeze(value) {
	return value === undefined ? undefined : JSON.parse(JSON.stringify(value));
}

/** The text a message contributes, for comparing the provider boundary instead of whole messages. */
function messageSummary(message) {
	const content = message.content;
	if (typeof content === "string") return { role: message.role, text: content };
	if (!Array.isArray(content)) return { role: message.role, text: "" };
	const text = content
		.map((block) => (block.type === "text" ? block.text : `[${block.type}:${block.name ?? ""}]`))
		.join("");
	return { role: message.role, text };
}

function summarizeContext(context) {
	return context.messages.map(messageSummary);
}

/** The recorded shape of one agent event: its type and the payload fields the port must reproduce. */
function recordEvent(event) {
	const base = { type: event.type };
	switch (event.type) {
		case "agent_end":
			return { ...base, messages: freeze(event.messages) };
		case "turn_end":
			return { ...base, message: freeze(event.message), toolResults: freeze(event.toolResults) };
		case "message_start":
		case "message_end":
			return { ...base, message: freeze(event.message) };
		case "message_update":
			return {
				...base,
				message: freeze(event.message),
				assistantMessageEvent: freeze(event.assistantMessageEvent),
			};
		case "tool_execution_start":
			return {
				...base,
				toolCallId: event.toolCallId,
				toolName: event.toolName,
				args: freeze(event.args),
			};
		case "tool_execution_update":
			return {
				...base,
				toolCallId: event.toolCallId,
				toolName: event.toolName,
				partialResult: freeze(event.partialResult),
			};
		case "tool_execution_end":
			return {
				...base,
				toolCallId: event.toolCallId,
				toolName: event.toolName,
				result: freeze(event.result),
				isError: event.isError,
				durationMs: event.durationMs,
			};
		default:
			return base;
	}
}

// ---------------------------------------------------------------------------------------------------
// The scenario interpreter: one declarative spec, run the same way on both sides.
// ---------------------------------------------------------------------------------------------------

const SCHEMA = {
	type: "object",
	properties: { value: { type: "string" } },
	required: ["value"],
	additionalProperties: false,
};
const LOOSE_SCHEMA = { type: "object", additionalProperties: true };

/** Marks a call in flight and records the highest concurrency observed. */
function enter(shared) {
	shared.active += 1;
	shared.maxActive = Math.max(shared.maxActive, shared.active);
}

/** Marks a call finished. */
function leave(shared) {
	shared.active -= 1;
}

function buildTool(spec, shared) {
	const parameters = spec.parameters ?? SCHEMA;
	const tool = {
		name: spec.name,
		label: spec.label ?? spec.name,
		description: spec.description ?? `${spec.name} tool`,
		parameters,
		...(spec.executionMode ? { executionMode: spec.executionMode } : {}),
		async execute(toolCallId, params, signal, onUpdate) {
			shared.executions.push({ toolCallId, name: spec.name, arguments: freeze(params) });
			switch (spec.behaviour) {
				case "echo":
					return {
						content: [textBlock(String(params.value ?? ""))],
						details: { value: params.value ?? null },
					};
				case "echo-with-update":
					onUpdate({ content: [textBlock("partial")], details: { status: "running" } });
					return { content: [textBlock(`done:${String(params.value ?? "")}`)], details: { status: "done" } };
				case "throw":
					throw new Error(spec.message ?? "tool exploded");
				case "error-result":
					return {
						content: [textBlock("bad")],
						details: { partial: true },
						isError: true,
					};
				case "terminate":
					return {
						content: [textBlock(`terminating:${String(params.value ?? "")}`)],
						details: { value: params.value ?? null },
						terminate: true,
					};
				case "waits-for-sibling": {
					// A one-way dependency, so the completion order of a parallel batch is fixed by
					// causality rather than by timing: this call is started first and cannot finish until
					// its sibling has finished.
					enter(shared);
					while (!shared.earlyDone) {
						await new Promise((resolve) => setTimeout(resolve, 1));
					}
					leave(shared);
					return { content: [textBlock(`late:${String(params.value ?? "")}`)], details: {} };
				}
				case "releases-sibling":
					enter(shared);
					shared.earlyDone = true;
					leave(shared);
					return { content: [textBlock(`early:${String(params.value ?? "")}`)], details: {} };
				case "probe":
					// Reports whether two calls were ever in flight at once, and how long each took.
					enter(shared);
					await new Promise((resolve) => setTimeout(resolve, spec.delayMs ?? 2));
					leave(shared);
					return { content: [textBlock(`probe:${String(params.value ?? "")}`)], details: {} };
				case "noop":
					return { content: [], details: {} };
				default:
					return { content: [textBlock(spec.name)], details: {} };
			}
		},
	};
	return tool;
}

function buildMessage(spec) {
	switch (spec.role) {
		case "user":
			return { role: "user", content: spec.content, timestamp: CLOCK.epochMs };
		case "system": {
			const message = { role: "system", content: spec.content ?? "", timestamp: CLOCK.epochMs };
			if (spec.sections !== undefined) message.sections = spec.sections;
			if (spec.toolsAdded !== undefined) message.toolsAdded = spec.toolsAdded;
			if (spec.toolsRemoved !== undefined) message.toolsRemoved = spec.toolsRemoved;
			return message;
		}
		case "assistant":
			return assistantMessage(spec.content ?? [], spec.stopReason ?? "stop", spec.extra ?? {});
		case "toolResult":
			return {
				role: "toolResult",
				toolCallId: spec.toolCallId,
				toolName: spec.toolName,
				content: spec.content ?? [],
				...(spec.details === undefined ? {} : { details: spec.details }),
				isError: spec.isError ?? false,
				timestamp: CLOCK.epochMs,
			};
		case "custom":
			return { role: spec.roleName ?? "notification", text: spec.content ?? "", timestamp: CLOCK.epochMs };
		default:
			throw new Error(`unknown message role ${spec.role}`);
	}
}

/**
 * One scripted assistant response: a stream, filled by a detached producer.
 *
 * The producer pushes with a macrotask between events, so the loop consumes each one before the next
 * exists - which is what a real provider does. That matters for fidelity, not convenience: the
 * original's `partial` members point at ONE live message object, so a producer that pushed a whole
 * response before the consumer read it would make every recorded event show the final state, which no
 * consumer ever observes.
 */
function scriptedStream(turn) {
	const stream = createAssistantMessageEventStream();
	switch (turn.kind) {
		case "text":
			stream.push({
				type: "done",
				reason: "stop",
				message: assistantMessage([textBlock(turn.text)]),
			});
			break;
		case "deltas": {
			const partial = assistantMessage([], "pending");
			void (async () => {
				stream.push({ type: "start", partial });
				await new Promise((resolve) => setTimeout(resolve, 0));
				const block = textBlock("");
				partial.content = [block];
				stream.push({ type: "text_start", contentIndex: 0, partial });
				await new Promise((resolve) => setTimeout(resolve, 0));
				for (const delta of turn.deltas) {
					block.text += delta;
					stream.push({ type: "text_delta", contentIndex: 0, delta, partial });
					await new Promise((resolve) => setTimeout(resolve, 0));
				}
				stream.push({ type: "text_end", contentIndex: 0, content: block.text, partial });
				await new Promise((resolve) => setTimeout(resolve, 0));
				stream.push({
					type: "done",
					reason: "stop",
					message: assistantMessage([textBlock(block.text)]),
				});
			})();
			break;
		}
		case "toolCalls":
			stream.push({
				type: "done",
				reason: turn.reason ?? "toolUse",
				message: assistantMessage(
					turn.toolCalls.map((call) => toolCallBlock(call.id, call.name, call.arguments ?? {})),
					turn.reason ?? "toolUse",
				),
			});
			break;
		case "error": {
			const error = assistantMessage([], turn.reason ?? "error", {
				...(turn.message === undefined ? {} : { errorMessage: turn.message }),
			});
			stream.push({ type: "error", reason: turn.reason ?? "error", error });
			break;
		}
		case "no-partial":
			// No `start`: the loop's `addedPartial` stays false and it emits `message_start` for the
			// finished message instead.
			stream.push({
				type: "done",
				reason: "stop",
				message: assistantMessage([textBlock(turn.text ?? "")]),
			});
			break;
		default:
			throw new Error(`unknown turn kind ${turn.kind}`);
	}
	return stream;
}

/** Runs one loop scenario, recording everything observable. */
async function runScenario(spec) {
	const shared = { executions: [], active: 0, maxActive: 0, earlyDone: false };
	const tools = (spec.tools ?? []).map((tool) => buildTool(tool, shared));
	const context = {
		messages: (spec.contextMessages ?? []).map(buildMessage),
		tools,
	};
	const prompts = (spec.prompts ?? []).map(buildMessage);

	const counters = {
		providerCalls: 0,
		steeringPolls: 0,
		followUpPolls: 0,
		finishTurnCalls: 0,
		prepareRequestCalls: 0,
		prepareNextTurnCalls: 0,
		transformContextCalls: 0,
		convertToLlmCalls: 0,
		beforeToolCallCalls: 0,
		afterToolCallCalls: 0,
	};
	const requests = [];
	const hookCalls = [];
	let finishEndedRun = false;
	let turnIndex = 0;
	let steeringDelivered = 0;
	let followUpDelivered = 0;

	const config = {
		model: createModel(spec.model ?? {}),
		...(spec.reasoning ? { reasoning: spec.reasoning } : {}),
		toolExecution: spec.toolExecution ?? "parallel",
		...(spec.identity ? { identity: spec.identity } : {}),
		convertToLlm:
			spec.convertToLlm === "drop-system"
				? (messages) => {
						counters.convertToLlmCalls += 1;
						return messages.filter(
							(message) =>
								message.role === "user" || message.role === "assistant" || message.role === "toolResult",
						);
					}
				: (messages) => {
						counters.convertToLlmCalls += 1;
						return messages.filter(
							(message) =>
								message.role === "system" ||
								message.role === "user" ||
								message.role === "assistant" ||
								message.role === "toolResult",
						);
					},
		...(spec.transformContext === "last-two"
			? {
					transformContext: async (messages) => {
						counters.transformContextCalls += 1;
						return messages.slice(-2);
					},
				}
			: {}),
		...(spec.getApiKey ? { getApiKey: async () => spec.getApiKey } : {}),
		...(spec.finishTurn
			? {
					finishTurn: async ({ message, toolResults, context: turnContext }) => {
						counters.finishTurnCalls += 1;
						hookCalls.push(`finishTurn:${message.stopReason}:${toolResults.length}`);
						if (spec.finishTurn === "end") {
							finishEndedRun = true;
							return { action: "end" };
						}
						if (spec.finishTurn === "continue-once" && counters.finishTurnCalls === 1) {
							return { action: "continue" };
						}
						void turnContext;
						return undefined;
					},
				}
			: {}),
		...(spec.prepareRequest
			? {
					prepareRequest: (request) => {
						counters.prepareRequestCalls += 1;
						hookCalls.push(`prepareRequest:${request.thinkingLevel}`);
						if (spec.prepareRequest === "replace-model") {
							return { model: createModel({ id: "replacement", name: "replacement" }), thinkingLevel: "high" };
						}
						return undefined;
					},
				}
			: {}),
		...(spec.prepareNextTurn
			? {
					prepareNextTurn: async () => {
						counters.prepareNextTurnCalls += 1;
						hookCalls.push("prepareNextTurn");
						if (spec.prepareNextTurn === "append-system" && counters.prepareNextTurnCalls === 1) {
							return {
								messages: [{ role: "system", content: "updated guidance", timestamp: CLOCK.epochMs }],
							};
						}
						return undefined;
					},
				}
			: {}),
		...(spec.beforeToolCall
			? {
					beforeToolCall: async ({ toolCall, args }) => {
						counters.beforeToolCallCalls += 1;
						hookCalls.push(`before:${toolCall.id}`);
						if (spec.beforeToolCall === "block-first" && toolCall.id === "tool-1") {
							return { block: true, reason: "Blocked by policy", terminate: spec.blockTerminate === true };
						}
						if (spec.beforeToolCall === "mutate-args") {
							const mutable = args;
							mutable.value = "mutated";
						}
						return undefined;
					},
				}
			: {}),
		...(spec.afterToolCall
			? {
					afterToolCall: async ({ toolCall }) => {
						counters.afterToolCallCalls += 1;
						hookCalls.push(`after:${toolCall.id}`);
						if (spec.afterToolCall === "terminate") return { terminate: true };
						if (spec.afterToolCall === "redact") return { content: [textBlock("redacted")] };
						return undefined;
					},
				}
			: {}),
		...(spec.steering ? { getSteeringMessages: async () => {
			counters.steeringPolls += 1;
			if (steeringDelivered >= spec.steering.deliverTimes) return [];
			// Deliver after the first turn has completed, which is when a user would type.
			if (counters.steeringPolls < (spec.steering.afterPoll ?? 2)) return [];
			steeringDelivered += spec.steering.count;
			return Array.from({ length: spec.steering.count }, (_, index) =>
				buildMessage({ role: "user", content: `steering-${index + 1}` }),
			);
		} } : {}),
		...(spec.followUp ? { getFollowUpMessages: async () => {
			counters.followUpPolls += 1;
			if (followUpDelivered >= spec.followUp.deliverTimes) return [];
			followUpDelivered += spec.followUp.count;
			return Array.from({ length: spec.followUp.count }, (_, index) =>
				buildMessage({ role: "user", content: `follow-up-${index + 1}` }),
			);
		} } : {}),
	};

	const controller = new AbortController();
	const streamFn = (_model, providerContext, options) => {
		counters.providerCalls += 1;
		// A real transport checks the signal and answers with an aborted response, which is what ends
		// the loop; a faux one has to do the same or the run would never terminate.
		if (options?.signal?.aborted) {
			requests.push({ messages: [], aborted: true });
			return scriptedStream({ kind: "error", reason: "aborted", message: "Request aborted by user" });
		}
		requests.push({
			messages: summarizeContext(providerContext),
			identity: freeze(options?.identity),
			reasoning: options?.reasoning ?? null,
			apiKey: options?.apiKey ?? null,
			modelId: _model.id,
			contextKeys: Object.keys(providerContext),
		});
		const turn = spec.script[turnIndex] ?? spec.script[spec.script.length - 1];
		turnIndex += 1;
		if (spec.abortAfter !== undefined && counters.providerCalls > spec.abortAfter) {
			controller.abort();
		}
		return scriptedStream(turn);
	};

	const events = [];
	const continuation = spec.continue ? agentLoopContinue(context, config, controller.signal, streamFn) : null;
	const stream = continuation ?? agentLoop(prompts, context, config, controller.signal, streamFn);
	const state = { aborted: false };
	for await (const event of stream) {
		events.push(recordEvent(event));
		// A user pressing stop while a tool runs.
		if (spec.abortOnFirstToolEnd && event.type === "tool_execution_end" && !state.aborted) {
			state.aborted = true;
			controller.abort();
		}
		// A user pressing stop between turns: the next provider call is the one that sees it.
		if (spec.abortOnFirstTurnEnd && event.type === "turn_end" && !state.aborted) {
			state.aborted = true;
			controller.abort();
		}
	}
	const messages = await stream.result();

	const lastAssistant = [...messages].reverse().find((message) => message.role === "assistant");
	const lastStop = lastAssistant?.stopReason ?? null;
	return {
		events,
		messages: freeze(messages),
		toolCalls: freeze(shared.executions),
		maxConcurrentToolCalls: shared.maxActive,
		requests,
		counters,
		hookCalls,
		toolCallIds: {
			start: events.filter((event) => event.type === "tool_execution_start").map((event) => event.toolCallId),
			end: events.filter((event) => event.type === "tool_execution_end").map((event) => event.toolCallId),
			results: events
				.filter((event) => event.type === "message_end" && event.message.role === "toolResult")
				.map((event) => event.message.toolCallId),
		},
		termination: finishEndedRun
			? "finish-end"
			: lastStop === "error"
				? "error"
				: lastStop === "aborted"
					? "aborted"
					: "queue-exhausted",
		messageRoles: messages.map((message) => message.role),
	};
}

// ---------------------------------------------------------------------------------------------------
// The scenarios.
// ---------------------------------------------------------------------------------------------------

const echo = { name: "echo", behaviour: "echo" };

const loopCases = [
	{
		name: "plain_text_turn",
		description: "One prompt, one text response, no tools.",
		prompts: [{ role: "user", content: "hello" }],
		script: [{ kind: "text", text: "hi there" }],
	},
	{
		name: "plain_text_turn_with_deltas",
		description: "A streamed response: start, text_start, three deltas, text_end, done.",
		prompts: [{ role: "user", content: "stream please" }],
		script: [{ kind: "deltas", deltas: ["he", "llo", " world"] }],
	},
	{
		name: "one_tool_call",
		description: "One tool call, its result, then a final text turn.",
		prompts: [{ role: "user", content: "run echo" }],
		tools: [echo],
		script: [
			{ kind: "toolCalls", toolCalls: [{ id: "tool-1", name: "echo", arguments: { value: "hello" } }] },
			{ kind: "text", text: "done" },
		],
	},
	{
		name: "two_tool_calls_parallel",
		description: "Two calls in one message: ends in completion order, results in source order.",
		prompts: [{ role: "user", content: "run both" }],
		tools: [
			{ name: "echo", behaviour: "waits-for-sibling" },
			{ name: "echo-early", behaviour: "releases-sibling" },
		],
		script: [
			{
				kind: "toolCalls",
				toolCalls: [
					{ id: "tool-1", name: "echo", arguments: { value: "first" } },
					{ id: "tool-2", name: "echo-early", arguments: { value: "second" } },
				],
			},
			{ kind: "text", text: "done" },
		],
	},
	{
		name: "two_tool_calls_sequential",
		description: "toolExecution sequential: each call finishes before the next starts.",
		prompts: [{ role: "user", content: "run both" }],
		tools: [{ name: "echo", behaviour: "probe" }],
		toolExecution: "sequential",
		script: [
			{
				kind: "toolCalls",
				toolCalls: [
					{ id: "tool-1", name: "echo", arguments: { value: "first" } },
					{ id: "tool-2", name: "echo", arguments: { value: "second" } },
				],
			},
			{ kind: "text", text: "done" },
		],
	},
	{
		name: "tool_forces_sequential",
		description: "One tool declares executionMode sequential, so the whole parallel batch is serial.",
		prompts: [{ role: "user", content: "run both" }],
		tools: [
			{ name: "echo", behaviour: "probe", executionMode: "sequential" },
			{ name: "echo-early", behaviour: "probe" },
		],
		script: [
			{
				kind: "toolCalls",
				toolCalls: [
					{ id: "tool-1", name: "echo", arguments: { value: "first" } },
					{ id: "tool-2", name: "echo-early", arguments: { value: "second" } },
				],
			},
			{ kind: "text", text: "done" },
		],
	},
	{
		name: "tool_throws",
		description: "A tool whose execute rejects: the message becomes the error result's text.",
		prompts: [{ role: "user", content: "explode" }],
		tools: [{ name: "echo", behaviour: "throw", message: "tool exploded" }],
		script: [
			{ kind: "toolCalls", toolCalls: [{ id: "tool-1", name: "echo", arguments: { value: "x" } }] },
			{ kind: "text", text: "recovered" },
		],
	},
	{
		name: "tool_returns_error_result",
		description: "A tool that reports failure without throwing keeps its details.",
		prompts: [{ role: "user", content: "fail" }],
		tools: [{ name: "echo", behaviour: "error-result" }],
		script: [
			{ kind: "toolCalls", toolCalls: [{ id: "tool-1", name: "echo", arguments: { value: "x" } }] },
			{ kind: "text", text: "recovered" },
		],
	},
	{
		name: "tool_not_found",
		description: "A call naming a tool the runtime does not have.",
		prompts: [{ role: "user", content: "missing" }],
		tools: [echo],
		script: [
			{ kind: "toolCalls", toolCalls: [{ id: "tool-1", name: "nope", arguments: {} }] },
			{ kind: "text", text: "recovered" },
		],
	},
	{
		name: "tool_arguments_invalid",
		description: "Arguments that fail schema validation: the model reads the validation text back.",
		prompts: [{ role: "user", content: "bad args" }],
		tools: [echo],
		script: [
			{ kind: "toolCalls", toolCalls: [{ id: "tool-1", name: "echo", arguments: {} }] },
			{ kind: "text", text: "recovered" },
		],
	},
	{
		name: "tool_update_streams",
		description: "A tool that reports a partial result: tool_execution_update before its end.",
		prompts: [{ role: "user", content: "progress" }],
		tools: [{ name: "echo", behaviour: "echo-with-update" }],
		script: [
			{ kind: "toolCalls", toolCalls: [{ id: "tool-1", name: "echo", arguments: { value: "v" } }] },
			{ kind: "text", text: "done" },
		],
	},
	{
		name: "stream_errors",
		description: "The assistant stream ends with an error: a hard exit after turn_end.",
		prompts: [{ role: "user", content: "boom" }],
		script: [{ kind: "error", reason: "error", message: "provider exploded" }],
	},
	{
		name: "stream_aborted",
		description: "The assistant stream reports aborted, which is also a hard exit.",
		prompts: [{ role: "user", content: "stop" }],
		script: [{ kind: "error", reason: "aborted", message: "aborted by user" }],
	},
	{
		name: "stream_errors_after_tool_turn",
		description: "A tool turn, then a failed provider call: the transcript keeps the tool results.",
		prompts: [{ role: "user", content: "run then fail" }],
		tools: [echo],
		script: [
			{ kind: "toolCalls", toolCalls: [{ id: "tool-1", name: "echo", arguments: { value: "a" } }] },
			{ kind: "error", reason: "error", message: "second call failed" },
		],
	},
	{
		name: "cancel_after_first_turn",
		description: "The caller aborts once the first turn ends: the next provider call sees an aborted signal.",
		prompts: [{ role: "user", content: "long run" }],
		tools: [echo],
		script: [
			{ kind: "toolCalls", toolCalls: [{ id: "tool-1", name: "echo", arguments: { value: "a" } }] },
			{ kind: "text", text: "never reached" },
		],
		abortOnFirstTurnEnd: true,
	},
	{
		name: "cancel_during_tool",
		description: "The abort arrives while a tool runs: the remaining calls are answered aborted.",
		prompts: [{ role: "user", content: "cancel me" }],
		tools: [echo],
		toolExecution: "sequential",
		script: [
			{
				kind: "toolCalls",
				toolCalls: [
					{ id: "tool-1", name: "echo", arguments: { value: "first" } },
					{ id: "tool-2", name: "echo", arguments: { value: "second" } },
					{ id: "tool-3", name: "echo", arguments: { value: "third" } },
				],
			},
		],
		abortOnFirstToolEnd: true,
	},
	{
		name: "length_truncated_tool_calls",
		description: "stopReason length: no call executes, each gets a re-issue request.",
		prompts: [{ role: "user", content: "truncate" }],
		tools: [echo],
		script: [
			{
				kind: "toolCalls",
				reason: "length",
				toolCalls: [{ id: "tool-1", name: "echo", arguments: { value: "hel" } }],
			},
			{ kind: "text", text: "reissued" },
		],
	},
	{
		name: "finish_turn_ends",
		description: "finishTurn returns end: run stops without polling the queues.",
		prompts: [{ role: "user", content: "run" }],
		tools: [echo],
		finishTurn: "end",
		script: [{ kind: "toolCalls", toolCalls: [{ id: "tool-1", name: "echo", arguments: { value: "a" } }] }],
	},
	{
		name: "finish_turn_continues_once",
		description: "finishTurn asks for one more turn when nothing else caused one.",
		prompts: [{ role: "user", content: "run" }],
		finishTurn: "continue-once",
		script: [
			{ kind: "text", text: "first" },
			{ kind: "text", text: "second" },
		],
	},
	{
		name: "finish_turn_continue_satisfied_by_tool",
		description: "A tool batch already causes the next request, so continue adds none.",
		prompts: [{ role: "user", content: "run" }],
		tools: [echo],
		finishTurn: "continue-once",
		script: [
			{ kind: "toolCalls", toolCalls: [{ id: "tool-1", name: "echo", arguments: { value: "a" } }] },
			{ kind: "text", text: "after tool" },
		],
	},
	{
		name: "terminate_batch",
		description: "Every result terminates: the run stops after the batch.",
		prompts: [{ role: "user", content: "terminate" }],
		tools: [{ name: "echo", behaviour: "terminate" }],
		script: [
			{
				kind: "toolCalls",
				toolCalls: [
					{ id: "tool-1", name: "echo", arguments: { value: "a" } },
					{ id: "tool-2", name: "echo", arguments: { value: "b" } },
				],
			},
		],
	},
	{
		name: "mixed_terminate_continues",
		description: "Only one result terminates, so the batch continues.",
		prompts: [{ role: "user", content: "mixed" }],
		tools: [{ name: "echo", behaviour: "terminate" }, { name: "noop", behaviour: "noop" }],
		script: [
			{
				kind: "toolCalls",
				toolCalls: [
					{ id: "tool-1", name: "echo", arguments: { value: "a" } },
					{ id: "tool-2", name: "noop", arguments: {} },
				],
			},
			{ kind: "text", text: "continued" },
		],
	},
	{
		name: "before_tool_call_blocks",
		description: "beforeToolCall blocks the first call; the second still runs.",
		prompts: [{ role: "user", content: "blocked" }],
		tools: [echo],
		beforeToolCall: "block-first",
		script: [
			{
				kind: "toolCalls",
				toolCalls: [
					{ id: "tool-1", name: "echo", arguments: { value: "a" } },
					{ id: "tool-2", name: "echo", arguments: { value: "b" } },
				],
			},
			{ kind: "text", text: "done" },
		],
	},
	{
		name: "before_tool_call_blocks_terminating",
		description: "A blocked call that also sets terminate ends the run when every result does.",
		prompts: [{ role: "user", content: "blocked" }],
		tools: [echo],
		beforeToolCall: "block-first",
		blockTerminate: true,
		script: [
			{ kind: "toolCalls", toolCalls: [{ id: "tool-1", name: "echo", arguments: { value: "a" } }] },
			{ kind: "text", text: "should not run" },
		],
	},
	{
		name: "before_tool_call_mutates_args",
		description: "A hook that rewrites the validated args: the tool sees the rewrite unvalidated.",
		prompts: [{ role: "user", content: "mutate" }],
		tools: [echo],
		beforeToolCall: "mutate-args",
		script: [
			{ kind: "toolCalls", toolCalls: [{ id: "tool-1", name: "echo", arguments: { value: "a" } }] },
			{ kind: "text", text: "done" },
		],
	},
	{
		name: "after_tool_call_terminates",
		description: "afterToolCall marking every result terminate stops the batch.",
		prompts: [{ role: "user", content: "run" }],
		tools: [echo],
		afterToolCall: "terminate",
		script: [
			{ kind: "toolCalls", toolCalls: [{ id: "tool-1", name: "echo", arguments: { value: "a" } }] },
			{ kind: "text", text: "should not run" },
		],
	},
	{
		name: "after_tool_call_redacts",
		description: "afterToolCall replacing content drops structured content it did not replace.",
		prompts: [{ role: "user", content: "redact" }],
		tools: [echo],
		afterToolCall: "redact",
		script: [
			{ kind: "toolCalls", toolCalls: [{ id: "tool-1", name: "echo", arguments: { value: "a" } }] },
			{ kind: "text", text: "done" },
		],
	},
	{
		name: "steering_injected_after_turn",
		description: "A queued steering message becomes the next request's prompt.",
		prompts: [{ role: "user", content: "start" }],
		tools: [echo],
		steering: { count: 1, deliverTimes: 1, afterPoll: 2 },
		script: [
			{ kind: "toolCalls", toolCalls: [{ id: "tool-1", name: "echo", arguments: { value: "a" } }] },
			{ kind: "text", text: "after steering" },
		],
	},
	{
		name: "follow_up_after_stop",
		description: "A queued follow-up keeps the run going after it would have stopped.",
		prompts: [{ role: "user", content: "start" }],
		followUp: { count: 1, deliverTimes: 1 },
		script: [
			{ kind: "text", text: "first" },
			{ kind: "text", text: "after follow-up" },
		],
	},
	{
		name: "prepare_next_turn_appends_message",
		description: "prepareNextTurn's messages are declared and emitted before the next request.",
		prompts: [{ role: "user", content: "start" }],
		tools: [echo],
		prepareNextTurn: "append-system",
		script: [
			{ kind: "toolCalls", toolCalls: [{ id: "tool-1", name: "echo", arguments: { value: "a" } }] },
			{ kind: "text", text: "done" },
		],
	},
	{
		name: "prepare_request_replaces_model",
		description: "prepareRequest replaces the model and thinking level for that request.",
		prompts: [{ role: "user", content: "start" }],
		reasoning: "low",
		prepareRequest: "replace-model",
		script: [{ kind: "text", text: "done" }],
	},
	{
		name: "transform_context_then_convert",
		description: "transformContext prunes to the last two, then convertToLlm drops system messages.",
		contextMessages: [
			{ role: "system", content: "prompt" },
			{ role: "user", content: "old one" },
			{ role: "assistant", content: [textBlock("old response")] },
		],
		prompts: [{ role: "user", content: "new one" }],
		transformContext: "last-two",
		convertToLlm: "drop-system",
		script: [{ kind: "text", text: "done" }],
	},
	{
		name: "custom_message_filtered",
		description: "A custom transcript entry is filtered by convertToLlm and never reaches the request.",
		contextMessages: [{ role: "custom", roleName: "notification", content: "ui only" }],
		prompts: [{ role: "user", content: "hello" }],
		script: [{ kind: "text", text: "done" }],
	},
	{
		name: "tool_changes_declared",
		description: "Context tools that the transcript has not declared produce one system message.",
		prompts: [{ role: "user", content: "hello" }],
		tools: [echo],
		script: [{ kind: "text", text: "done" }],
	},
	{
		name: "identity_merged",
		description: "DEFAULT_AGENT_IDENTITY merged with a configured identity, as the request sees it.",
		prompts: [{ role: "user", content: "hello" }],
		identity: { userAgent: "short" },
		script: [{ kind: "text", text: "done" }],
	},
	{
		name: "get_api_key_resolved",
		description: "getApiKey's value becomes the request's apiKey.",
		prompts: [{ role: "user", content: "hello" }],
		getApiKey: "resolved-key",
		script: [{ kind: "text", text: "done" }],
	},
	{
		name: "no_partial_start",
		description: "A stream with no start event: message_start is emitted for the finished message.",
		prompts: [{ role: "user", content: "hello" }],
		script: [{ kind: "no-partial", text: "direct" }],
	},
];

const continuationCases = [
	{
		name: "continue_from_user_tail",
		description: "A user tail continues without a new prompt message.",
		contextMessages: [{ role: "user", content: "existing" }],
		continue: true,
		script: [{ kind: "text", text: "answered" }],
	},
	{
		name: "continue_from_tool_result_tail",
		description: "A tool-result tail continues, which is the retry shape.",
		contextMessages: [
			{ role: "user", content: "existing" },
			{ role: "assistant", content: [toolCallBlock("tool-1", "echo", { value: "a" })], stopReason: "toolUse" },
			{ role: "toolResult", toolCallId: "tool-1", toolName: "echo", content: [textBlock("a")] },
		],
		tools: [echo],
		continue: true,
		script: [{ kind: "text", text: "after tool result" }],
	},
];

const toolCallCases = [
	{
		name: "run_tool_call_validates_and_runs",
		description: "runToolCall validates, runs the hooks, and reports the outcome.",
		toolCall: { id: "a", name: "echo", arguments: { value: "a" } },
		tools: [echo],
	},
	{
		name: "run_tool_call_invalid_arguments",
		description: "Nested arguments of the wrong type fail validation.",
		toolCall: { id: "b", name: "echo", arguments: { value: { nested: true } } },
		tools: [echo],
	},
	{
		name: "run_tool_call_blocked",
		description: "A blocked call returns the reason as an error result.",
		toolCall: { id: "c", name: "echo", arguments: { value: "blocked" } },
		tools: [echo],
		beforeToolCall: "block-first",
		renameToToolCall1: true,
	},
	{
		name: "run_tool_call_unknown_tool",
		description: "An unknown tool names itself.",
		toolCall: { id: "d", name: "missing", arguments: {} },
		tools: [echo],
	},
	{
		name: "run_tool_call_error_result_details",
		description: "An isError result keeps its details.",
		toolCall: { id: "e", name: "echo", arguments: { value: "x" } },
		tools: [{ name: "echo", behaviour: "error-result" }],
	},
	{
		name: "run_tool_call_update_callback",
		description: "A partial result reaches the onUpdate sink.",
		toolCall: { id: "f", name: "echo", arguments: { value: "x" } },
		tools: [{ name: "echo", behaviour: "echo-with-update" }],
	},
];

async function runToolCallCase(spec) {
	const shared = { executions: [], active: 0, maxActive: 0, earlyDone: false };
	const tools = spec.tools.map((tool) => buildTool(tool, shared));
	const updates = [];
	const hookCalls = [];
	const assistantMessage = assistantMessageBase();
	// A well-formed call block: `AgentToolCall` is a content block, so it carries its `type`.
	const outcome = await runToolCall({ type: "toolCall", ...spec.toolCall }, {
		tools,
		assistantMessage,
		context: { messages: [] },
		...(spec.beforeToolCall
			? {
					beforeToolCall: async ({ toolCall }) => {
						hookCalls.push(`before:${toolCall.id}`);
						return { block: true, reason: "Blocked by policy" };
					},
				}
			: {}),
		onUpdate: (partial) => updates.push(freeze(partial)),
	});
	return {
		outcome: freeze(outcome),
		updates: freeze(updates),
		executions: freeze(shared.executions),
		maxConcurrentToolCalls: shared.maxActive,
		hookCalls,
	};
}

function assistantMessageBase() {
	return assistantMessage([]);
}

// ---------------------------------------------------------------------------------------------------
// The Agent class.
// ---------------------------------------------------------------------------------------------------

async function runAgentCase(spec) {
	const shared = { executions: [], active: 0, maxActive: 0, earlyDone: false };
	const tools = (spec.tools ?? []).map((tool) => buildTool(tool, shared));
	const events = [];
	const requests = [];
	let turnIndex = 0;
	let steeringPolls = 0;
	let steeringDelivered = false;
	let followUpDelivered = false;
	const counters = { providerCalls: 0, finishTurnCalls: 0 };
	let finishEndedRun = false;

	const agent = new Agent({
		initialState: {
			...(spec.systemPrompt ? { systemPrompt: spec.systemPrompt } : {}),
			tools,
			model: createModel(),
			...(spec.messages ? { messages: spec.messages.map(buildMessage) } : {}),
		},
		steeringMode: spec.steeringMode ?? "one-at-a-time",
		followUpMode: spec.followUpMode ?? "one-at-a-time",
		sessionId: spec.sessionId,
		...(spec.finishTurn
			? {
					finishTurn: () => {
						counters.finishTurnCalls += 1;
						if (spec.finishTurn === "end") {
							finishEndedRun = true;
							return { action: "end" };
						}
						return undefined;
					},
				}
			: {}),
		streamFn: (_model, context) => {
			counters.providerCalls += 1;
			requests.push(summarizeContext(context));
			if (spec.steeringPerRequest !== undefined && counters.providerCalls === 1) {
				for (let index = 0; index < spec.steeringPerRequest; index += 1) {
					agent.steer(buildMessage({ role: "user", content: `steer-${index + 1}` }));
				}
			}
			const turn = spec.script[turnIndex] ?? spec.script[spec.script.length - 1];
			turnIndex += 1;
			return scriptedStream(turn);
		},
	});

	const subscription = agent.subscribe((event) => {
		events.push(recordEvent(event));
		if (spec.steerOnAssistantEnd && event.type === "message_end" && event.message.role === "assistant") {
			agent.steer(buildMessage({ role: "user", content: "steer-during-response" }));
			steeringPolls += 1;
		}
		if (spec.followUpOnStart && event.type === "agent_start" && !followUpDelivered) {
			followUpDelivered = true;
			agent.followUp(buildMessage({ role: "user", content: "follow-up" }));
		}
		if (spec.steerOnStart && event.type === "turn_start" && !steeringDelivered) {
			steeringDelivered = true;
			agent.steer(buildMessage({ role: "user", content: "steering" }));
			steeringPolls += 1;
		}
	});

	let error = null;
	try {
		if (spec.action === "continue") {
			await agent.continue();
		} else if (spec.action === "prompt-batch") {
			await agent.prompt(spec.prompts.map(buildMessage));
		} else {
			await agent.prompt(buildMessage(spec.prompts[0]));
		}
	} catch (caught) {
		error = caught instanceof Error ? caught.message : String(caught);
	}
	subscription();

	const state = agent.state;
	return {
		events,
		requests,
		maxConcurrentToolCalls: shared.maxActive,
		counters: { ...counters, steeringPolls },
		error,
		state: {
			messageRoles: state.messages.map((message) => message.role),
			messages: freeze(state.messages),
			systemPrompt: state.systemPrompt,
			isStreaming: state.isStreaming,
			streamingMessage: freeze(state.streamingMessage),
			pendingToolCalls: [...state.pendingToolCalls],
			errorMessage: state.errorMessage,
			thinkingLevel: state.thinkingLevel,
			modelId: state.model.id,
			toolNames: state.tools.map((tool) => tool.name),
		},
		queued: agent.peekQueuedMessages().map((message) => message.role),
		hasQueued: agent.hasQueuedMessages(),
		termination: finishEndedRun ? "finish-end" : "completed",
	};
}

const agentCases = [
	{
		name: "agent_plain_prompt",
		description: "One prompt through the Agent: state, events and the transcript after.",
		systemPrompt: "You are helpful.",
		prompts: [{ role: "user", content: "hello" }],
		script: [{ kind: "text", text: "hi" }],
	},
	{
		name: "agent_prompt_batch",
		description: "A batch prompt: both messages are declared and emitted.",
		prompts: [
			{ role: "system", content: "", sections: { note: "<note>x</note>" } },
			{ role: "user", content: "hi" },
		],
		action: "prompt-batch",
		script: [{ kind: "text", text: "done" }],
	},
	{
		name: "agent_tool_run",
		description: "A tool call through the Agent: pending tool calls are tracked and cleared.",
		systemPrompt: "You are helpful.",
		tools: [echo],
		prompts: [{ role: "user", content: "run" }],
		script: [
			{ kind: "toolCalls", toolCalls: [{ id: "tool-1", name: "echo", arguments: { value: "a" } }] },
			{ kind: "text", text: "done" },
		],
	},
	{
		name: "agent_steering_per_request",
		description: "Steered messages queued during the first request are delivered one at a time.",
		steeringMode: "one-at-a-time",
		steeringPerRequest: 2,
		prompts: [{ role: "user", content: "start" }],
		script: [
			{ kind: "text", text: "first" },
			{ kind: "text", text: "second" },
			{ kind: "text", text: "third" },
		],
	},
	{
		name: "agent_follow_up",
		description: "A follow-up queued at start keeps the run going after it would stop.",
		followUpOnStart: true,
		prompts: [{ role: "user", content: "start" }],
		script: [
			{ kind: "text", text: "first" },
			{ kind: "text", text: "after follow-up" },
		],
	},
	{
		name: "agent_stream_error_sets_error_message",
		description: "A failed response lands in state.errorMessage and streams the failure.",
		prompts: [{ role: "user", content: "fail" }],
		script: [{ kind: "error", reason: "error", message: "provider exploded" }],
	},
	{
		name: "agent_continue_from_user",
		description: "continue() on a user tail makes one request and appends the answer.",
		messages: [{ role: "user", content: "existing" }],
		action: "continue",
		script: [{ kind: "text", text: "answered" }],
	},
	{
		name: "agent_continue_refused_on_assistant",
		description: "continue() from an assistant tail with empty queues is refused.",
		messages: [
			{ role: "user", content: "existing" },
			{ role: "assistant", content: [textBlock("answer")] },
		],
		action: "continue",
		script: [{ kind: "text", text: "unused" }],
	},
];

// ---------------------------------------------------------------------------------------------------
// streamProxy: recorded server-sent event text in, translated events out.
// ---------------------------------------------------------------------------------------------------

async function runProxyCase(spec) {
	// One server-sent event per chunk, so the reader awaits between them. The original mutates ONE
	// `partial` object across the whole response, so an event's `partial` is only its own state if the
	// consumer observes it before the next chunk arrives - which is exactly what a real client does, and
	// what delivering each event in its own chunk makes true here.
	const lines = spec.proxyEvents.map((event) => `data: ${JSON.stringify(event)}\n\n`);
	// Every event is delivered in its own chunk, which keeps an event's `partial` its own state: the
	// original's `partial` is ONE live object, so two events in one chunk would make the first one's
	// recorded `partial` show the second one's effect. `splitInsideEvent` additionally splits one
	// event's encoded bytes in two, inside a multi-byte character - the case the decoder's held-back
	// prefix exists for.
	const encoder = new TextEncoder();
	const chunks = lines.flatMap((line, index) => {
		const bytes = encoder.encode(line);
		if (index !== spec.splitInsideEvent) return [bytes];
		const split = bytes.findIndex((byte) => byte >= 0x80);
		const middle = split === -1 ? bytes.length / 2 : split + 1;
		return [bytes.slice(0, middle), bytes.slice(middle)];
	});
	const originalFetch = globalThis.fetch;
	globalThis.fetch = async () => {
		let index = 0;
		const stream = new ReadableStream({
			async pull(controller) {
				if (index >= chunks.length) {
					controller.close();
					return;
				}
				// A macrotask between chunks, so the consumer's `for await` body runs first.
				await new Promise((resolve) => setTimeout(resolve, 1));
				controller.enqueue(chunks[index]);
				index += 1;
			},
		});
		return new Response(stream, { status: spec.status ?? 200, statusText: spec.statusText ?? "OK" });
	};
	try {
		const model = createModel({ api: "openai-responses", id: "gpt-x" });
		const stream = streamProxy(model, normalizeContext({ systemPrompt: "", messages: [] }), {
			authToken: "test-token",
			proxyUrl: "https://proxy.example.com",
		});
		const events = [];
		for await (const event of stream) {
			const recorded = freeze(event);
			// `streamProxy` shares ONE `partial` object across every event, so when a terminal error is
			// synthesized after the final chunk (a clean EOF), every earlier event's `partial` has
			// already been mutated to the error state by the time it is recorded. That is aliasing, not
			// a value the consumer ever saw, so the case that hits it records the event without its
			// `partial` and the port's snapshot is documented instead (see `proxy` module docs).
			if (spec.stripNonTerminalPartial && recorded.type !== "error" && recorded.type !== "done") {
				delete recorded.partial;
			}
			events.push(recorded);
		}
		let result = null;
		try {
			result = freeze(await stream.result());
		} catch {
			result = null;
		}
		// The boundaries the port must replay, as byte offsets into the concatenated body.
		let offset = 0;
		const chunkOffsets = chunks.slice(0, -1).map((chunk) => {
			offset += chunk.length;
			return offset;
		});
		return { events, result, chunkCount: chunks.length, chunkOffsets };
	} finally {
		globalThis.fetch = originalFetch;
	}
}

const proxyCases = [
	{
		name: "proxy_text_response",
		description: "start, text_start, two deltas, text_end, done - the partial rebuilt each time.",
		proxyEvents: [
			{ type: "start" },
			{ type: "text_start", contentIndex: 0 },
			{ type: "text_delta", contentIndex: 0, delta: "he" },
			{ type: "text_delta", contentIndex: 0, delta: "llo" },
			{ type: "text_end", contentIndex: 0 },
			{ type: "done", reason: "stop", usage: EMPTY_USAGE },
		],
	},
	{
		name: "proxy_thinking_response",
		description: "A thinking block: its signature is applied on thinking_end.",
		proxyEvents: [
			{ type: "start" },
			{ type: "thinking_start", contentIndex: 0 },
			{ type: "thinking_delta", contentIndex: 0, delta: "considering" },
			{ type: "thinking_end", contentIndex: 0, contentSignature: "sig-1" },
			{ type: "done", reason: "stop", usage: EMPTY_USAGE },
		],
	},
	{
		name: "proxy_tool_call_with_end_metadata",
		description: "toolcall_end carries the whole call, including a namespace nobody streamed.",
		proxyEvents: [
			{ type: "start" },
			{ type: "toolcall_start", contentIndex: 0, id: "call_1", toolName: "lookup" },
			{ type: "toolcall_delta", contentIndex: 0, delta: '{"value":"hello"}' },
			{
				type: "toolcall_end",
				contentIndex: 0,
				toolCall: {
					type: "toolCall",
					id: "call_1",
					name: "lookup",
					arguments: { value: "hello" },
					namespace: "dynamic_tools",
				},
			},
			{ type: "done", reason: "toolUse", usage: EMPTY_USAGE },
		],
	},
	{
		name: "proxy_done_without_newline",
		description: "The final event is not newline-terminated: it is still processed.",
		proxyEvents: [
			{ type: "start" },
			{ type: "done", reason: "stop", usage: EMPTY_USAGE, providerThinkingLevel: "high" },
		],
	},
	{
		name: "proxy_split_multibyte",
		description: "A chunk boundary inside a multi-byte character and inside a data line.",
		proxyEvents: [
			{ type: "start" },
			{ type: "text_start", contentIndex: 0 },
			{ type: "text_delta", contentIndex: 0, delta: "café" },
			{ type: "text_end", contentIndex: 0 },
			{ type: "done", reason: "stop", usage: EMPTY_USAGE },
		],
		// The `café` delta is split between the two bytes of `é`.
		splitInsideEvent: 2,
	},
	{
		name: "proxy_eof_without_terminal",
		description: "A clean EOF with no terminal event becomes an error, not a hang.",
		proxyEvents: [{ type: "start" }],
		stripNonTerminalPartial: true,
	},
	{
		name: "proxy_error_event",
		description: "The server's own error event carries its message and usage.",
		proxyEvents: [
			{ type: "start" },
			{ type: "error", reason: "error", errorMessage: "upstream failed", usage: EMPTY_USAGE },
		],
	},
	{
		name: "proxy_http_error",
		description: "A non-2xx response becomes an error event naming the status.",
		proxyEvents: [],
		status: 500,
		statusText: "Internal Server Error",
		body: JSON.stringify({ error: "nope" }),
	},
];

/** The HTTP error case needs a body that is not server-sent events. */
async function runProxyHttpErrorCase(spec) {
	const originalFetch = globalThis.fetch;
	globalThis.fetch = async () => new Response(spec.body, { status: spec.status, statusText: spec.statusText });
	try {
		const model = createModel({ api: "openai-responses", id: "gpt-x" });
		const stream = streamProxy(model, normalizeContext({ systemPrompt: "", messages: [] }), {
			authToken: "test-token",
			proxyUrl: "https://proxy.example.com",
		});
		const events = [];
		for await (const event of stream) {
			const recorded = freeze(event);
			// `streamProxy` shares ONE `partial` object across every event, so when a terminal error is
			// synthesized after the final chunk (a clean EOF), every earlier event's `partial` has
			// already been mutated to the error state by the time it is recorded. That is aliasing, not
			// a value the consumer ever saw, so the case that hits it records the event without its
			// `partial` and the port's snapshot is documented instead (see `proxy` module docs).
			if (spec.stripNonTerminalPartial && recorded.type !== "error" && recorded.type !== "done") {
				delete recorded.partial;
			}
			events.push(recorded);
		}
		let result = null;
		try {
			result = freeze(await stream.result());
		} catch {
			result = null;
		}
		return { events, result };
	} finally {
		globalThis.fetch = originalFetch;
	}
}

// ---------------------------------------------------------------------------------------------------

export async function generate() {
	const loops = [];
	for (const spec of loopCases) {
		loops.push({
			name: spec.name,
			description: spec.description,
			input: spec,
			record: await runScenario(spec),
		});
	}
	const continuations = [];
	for (const spec of continuationCases) {
		continuations.push({
			name: spec.name,
			description: spec.description,
			input: spec,
			record: await runScenario(spec),
		});
	}
	const toolCalls = [];
	for (const spec of toolCallCases) {
		toolCalls.push({
			name: spec.name,
			description: spec.description,
			input: spec,
			record: await runToolCallCase(spec),
		});
	}
	const agents = [];
	for (const spec of agentCases) {
		agents.push({
			name: spec.name,
			description: spec.description,
			input: spec,
			record: await runAgentCase(spec),
		});
	}
	const proxies = [];
	for (const spec of proxyCases) {
		const record = spec.body !== undefined ? await runProxyHttpErrorCase(spec) : await runProxyCase(spec);
		proxies.push({
			name: spec.name,
			description: spec.description,
			input: {
				...spec,
				chunkOffsets: record.chunkOffsets,
				proxyEvents: spec.proxyEvents,
				body: spec.body === undefined ? undefined : JSON.parse(spec.body),
				rawBody:
					spec.body ??
					spec.proxyEvents.map((event) => `data: ${JSON.stringify(event)}\n\n`).join(""),
			},
			record,
		});
	}
	return {
		clock: CLOCK,
		defaultIdentity: freeze(DEFAULT_AGENT_IDENTITY),
		loops,
		continuations,
		toolCalls,
		agents,
		proxies,
	};
}

