// Golden values for the Mistral adapter (api/mistral-conversations.ts).
//
// Mistral is the second template and the hardest of the two: the transcript is converted to the API's
// own message shape, the body's camelCase members are remapped to snake_case, tool-call ids are
// re-derived, and the SSE response is read into text, thinking and tool-call blocks. So the suite
// records:
//
//   1. The request, byte for byte: the URL (base URL as a directory plus `/v1/chat/completions`), the
//      header list in order including the `x-affinity` affinity header, and the body text.
//   2. Every event and the terminal message, including usage and the priced cost.
//   3. The failures: a non-2xx with a plain body, a non-2xx with a JSON body, an unknown finish
//      reason, an unterminated stream, and a `[DONE]` sentinel that ends the response.
//
// The transport is a scripted `fetch` and the clock is pinned, as in the pi-messages suite.

import { registerHooks } from "node:module";

// The provider imports the workspace packages, whose `exports` point at `dist/` - and a source
// checkout has no `dist/`. Each has a `source` condition, so this is the resolution the workspace's
// own vitest config uses. Registered before the dynamic imports below, which is why they are
// dynamic: a static import would resolve before this module body runs.
registerHooks({
	resolve(specifier, context, nextResolve) {
		if (specifier === "@earendil-works/pi-schema") {
			return { url: "file:///home/malachi/pi/packages/schema/src/index.ts", shortCircuit: true };
		}
		if (specifier === "@earendil-works/pi-schema/formats") {
			return {
				url: "file:///home/malachi/pi/packages/schema/src/formats/index.ts",
				shortCircuit: true,
			};
		}
		if (specifier === "@earendil-works/pi-telemetry") {
			return {
				url: "file:///home/malachi/pi/packages/telemetry/src/index.ts",
				shortCircuit: true,
			};
		}
		return nextResolve(specifier, context);
	},
});

const SOURCE = "/home/malachi/pi/packages/ai/src";
const FIXED_NOW = 1731000000000;

function stripStacks(value) {
	if (Array.isArray(value)) return value.map(stripStacks);
	if (value === null || typeof value !== "object") return value;
	const copy = {};
	for (const [key, inner] of Object.entries(value)) {
		if (key === "stack") continue;
		copy[key] = stripStacks(inner);
	}
	return copy;
}

export async function generate() {
	const { stream, streamSimple } = await import(`${SOURCE}/api/mistral-conversations.ts`);
	const { normalizeContext } = await import(`${SOURCE}/utils/transcript.ts`);

	const realNow = Date.now;
	const realPerformanceNow = performance.now;
	Date.now = () => FIXED_NOW;
	Object.defineProperty(performance, "now", { value: () => 0, configurable: true, writable: true });

	try {
		const usage = {
			input: 12,
			output: 7,
			cacheRead: 4,
			cacheWrite: 0,
			totalTokens: 23,
			cost: { input: 0.000024, output: 0.000042, cacheRead: 0.0000008, cacheWrite: 0, total: 0.0000668 },
		};

		const model = {
			id: "mistral-large-latest",
			name: "Mistral Large",
			api: "mistral-conversations",
			provider: "mistral",
			baseUrl: "https://api.mistral.ai",
			reasoning: false,
			input: ["text", "image"],
			cost: { input: 2, output: 6, cacheRead: 0.2, cacheWrite: 0 },
			contextWindow: 128000,
			maxTokens: 16384,
		};

		const baseContext = {
			messages: [{ role: "user", content: "Hello", timestamp: 1700000000000 }],
		};

		const respond = (chunks, { status = 200, statusText = "OK", headers = {} } = {}) => {
			const calls = [];
			const encoder = new TextEncoder();
			const encoded = chunks.map((chunk) => (typeof chunk === "string" ? encoder.encode(chunk) : chunk));
			const responseChunks = encoded.map((chunk) => Buffer.from(chunk).toString("base64"));
			const fetch = async (url, init) => {
				// The adapter passes a `Headers`, whose entries are lowercased and in its own order.
				const headerEntries = init.headers instanceof Headers ? [...init.headers.entries()] : Object.entries(init.headers ?? {});
				calls.push({
					url: String(url),
					method: init.method,
					headers: Object.fromEntries(headerEntries),
					headerNames: headerEntries.map(([name]) => name),
					body: init.body === undefined ? null : JSON.parse(init.body),
					bodyText: init.body ?? null,
				});
				let index = 0;
				return {
					ok: status >= 200 && status < 300,
					status,
					statusText,
					headers: new Headers(headers),
					text: async () =>
						new TextDecoder().decode(Buffer.concat(encoded.map((chunk) => Buffer.from(chunk)))),
					body: {
						getReader() {
							return {
								async read() {
									if (index >= encoded.length) return { done: true, value: undefined };
									return { done: false, value: encoded[index++] };
								},
								releaseLock() {},
								async cancel() {},
							};
						},
					},
				};
			};
			return { fetch, calls, responseChunks };
		};

		const run = async ({ events, raw, options = {}, context = baseContext, response, simple = false, model_ = model }) => {
			// A scenario that passes its own model contributes only the members it changed, so the
			// fixture stays a diff against the base model rather than a second full copy.
			const modelOverride = model_ === model ? null : model_;
			const scripted = response ?? (raw !== undefined ? { raw } : {});
			const chunks =
				scripted.raw !== undefined
					? scripted.raw
					: (events ?? scripted.events ?? []).map((event) => `data: ${JSON.stringify(event)}\n\n`);
			const { fetch, calls, responseChunks } = respond(chunks, scripted);
			const optionsForRecord = JSON.parse(JSON.stringify(options ?? {}));
			const eventStream = simple
				? streamSimple(model_, normalizeContext(context), { ...options, fetch })
				: stream(model_, normalizeContext(context), { ...options, fetch });
			const observed = [];
			for await (const event of eventStream) {
				observed.push(JSON.parse(JSON.stringify(event)));
			}
			const result = await eventStream.result();
			return {
				request: calls[0] ?? null,
				requestCount: calls.length,
				responseChunks,
				options: optionsForRecord,
				// The scenario's own context, so a replay builds the same transcript. Without it the
				// port can only fall back to the base transcript, and every scenario that changes the
				// messages compares its body against `Hello`.
				context: JSON.parse(JSON.stringify(context)),
				simple,
				modelOverride: modelOverride === null ? null : JSON.parse(JSON.stringify(modelOverride)),
				events: stripStacks(observed),
				eventTypes: observed.map((event) => event.type),
				result: stripStacks(JSON.parse(JSON.stringify(result))),
			};
		};

		const scenarios = {};


		// Text, then a tool call, then a `done` with usage. The call carries an id that must survive.
		scenarios.text_and_tool_call = await run({
			events: [
				{ id: "cmpl-1", choices: [{ finish_reason: null, delta: { content: "Hel" } }] },
				{ id: "cmpl-1", choices: [{ finish_reason: null, delta: { content: "lo" } }] },
				{
					id: "cmpl-1",
					choices: [
						{
							finish_reason: null,
							delta: {
								tool_calls: [
									{ id: "call_12345", index: 0, function: { name: "read", arguments: '{"path":' } },
								],
							},
						},
					],
				},
				{
					id: "cmpl-1",
					choices: [
						{
							finish_reason: null,
							delta: { tool_calls: [{ index: 0, function: { name: "read", arguments: '"a.txt"}' } }] },
						},
					],
				},
				{
					id: "cmpl-1",
					choices: [{ finish_reason: "tool_calls", delta: {} }],
					usage: { prompt_tokens: 12, completion_tokens: 7, total_tokens: 23 },
				},
			],
			options: { apiKey: "test-key", maxTokens: 100, temperature: 0.5 },
		});

		// Thinking chunks, then text, then a stop.
		scenarios.thinking_then_text = await run({
			events: [
				{
					choices: [
						{
							finish_reason: null,
							delta: { content: [{ type: "thinking", thinking: [{ type: "text", text: "Let me " }] }] },
						},
					],
				},
				{
					choices: [
						{
							finish_reason: null,
							delta: { content: [{ type: "thinking", thinking: [{ type: "text", text: "think." }] }] },
						},
					],
				},
				{
					choices: [{ finish_reason: null, delta: { content: [{ type: "text", text: "Answer" }] } }],
				},
				{ choices: [{ finish_reason: "stop", delta: {} }] },
			],
			options: { apiKey: "test-key" },
			model_: { ...model, reasoning: true },
		});

		// A plain-string content array and an empty delta, which must not open a block.
		scenarios.empty_deltas = await run({
			events: [
				{ choices: [{ finish_reason: null, delta: { content: "" } }] },
				{ choices: [{ finish_reason: null, delta: { content: [{ type: "text", text: "" }] } }] },
				{ choices: [{ finish_reason: null, delta: { content: "x" } }] },
				{ choices: [{ finish_reason: "length", delta: {} }] },
			],
			options: { apiKey: "test-key" },
		});

		// The full request: prompt caching with a session, a forced tool choice and reasoning effort.
		scenarios.full_options = await run({
			events: [{ choices: [{ finish_reason: "stop", delta: {} }] }],
			options: {
				apiKey: "test-key",
				sessionId: "sess-9",
				toolChoice: { type: "function", function: { name: "read" } },
				promptMode: "reasoning",
				reasoningEffort: "high",
				temperature: 0.2,
				maxTokens: 2048,
				headers: { "x-custom": "1" },
			},
			model_: { ...model, reasoning: true },
		});

		// `streamSimple` on a model with a thinking-level map: `reasoning_effort`, never `prompt_mode`.
		scenarios.stream_simple_effort = await run({
			events: [{ choices: [{ finish_reason: "stop", delta: {} }] }],
			options: { apiKey: "test-key", reasoning: "medium" },
			simple: true,
			model_: {
				...model,
				reasoning: true,
				thinkingLevelMap: { off: "none", low: "low", medium: "medium", high: "high" },
			},
		});

		// `streamSimple` clamps `max_tokens` against the estimated input size, which only shows in the
		// body when the context window is small enough for the clamp to bind.
		scenarios.stream_simple_clamped = await run({
			events: [{ choices: [{ finish_reason: "stop", delta: {} }] }],
			options: { apiKey: "test-key" },
			simple: true,
			model_: { ...model, contextWindow: 8000, maxTokens: 4000 },
			context: {
				messages: [{ role: "user", content: "a".repeat(10000), timestamp: 1700000000000 }],
			},
		});

		// `streamSimple` on a reasoning model without a map: `prompt_mode: "reasoning"`.
		scenarios.stream_simple_prompt_mode = await run({
			events: [{ choices: [{ finish_reason: "stop", delta: {} }] }],
			options: { apiKey: "test-key", reasoning: "high" },
			simple: true,
			model_: { ...model, reasoning: true },
		});

		// A tool declaration with a strict schema, so the request body carries the rewrite.
		scenarios.tool_declarations = await run({
			events: [{ choices: [{ finish_reason: "stop", delta: {} }] }],
			options: { apiKey: "test-key" },
			context: {
				messages: [
					{
						role: "system",
						content: "You are pi.",
						toolsAdded: [
							{
								name: "read",
								description: "Read a file",
								parameters: {
									type: "object",
									properties: { path: { type: "string" }, limit: { type: "number" } },
									required: ["path"],
								},
							},
							{
								name: "grep",
								description: "Search",
								parameters: { type: "object", properties: {}, additionalProperties: false },
								constrainedSampling: { type: "json_schema", strict: "prefer" },
							},
						],
						timestamp: 0,
					},
					{ role: "user", content: "Hello", timestamp: 1700000000000 },
				],
			},
			model_: { ...model, compat: { supportsStrictMode: true } },
		});

		// An unanswered tool call in the transcript gets a synthetic result before the request.
		scenarios.orphaned_tool_call = await run({
			events: [{ choices: [{ finish_reason: "stop", delta: {} }] }],
			options: { apiKey: "test-key" },
			context: {
				messages: [
					{ role: "user", content: "go", timestamp: 1700000000000 },
					{
						role: "assistant",
						content: [
							{ type: "toolCall", id: "call_abc1234", name: "read", arguments: { path: "a" } },
						],
						api: "mistral-conversations",
						provider: "mistral",
						model: "mistral-large-latest",
						usage: {
							input: 1,
							output: 1,
							cacheRead: 0,
							cacheWrite: 0,
							totalTokens: 2,
							cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
						},
						stopReason: "toolUse",
						timestamp: 1700000000001,
					},
				],
			},
		});

		// A tool call with a foreign id and its result, so the id rewriter runs.
		scenarios.foreign_tool_call_id = await run({
			events: [{ choices: [{ finish_reason: "stop", delta: {} }] }],
			options: { apiKey: "test-key" },
			context: {
				messages: [
					{ role: "user", content: "go", timestamp: 1700000000000 },
					{
						role: "assistant",
						content: [
							{
								type: "toolCall",
								id: "toolu_01ABCdefGHIjklMNO|very-long",
								name: "read",
								arguments: { path: "a" },
							},
						],
						api: "anthropic-messages",
						provider: "anthropic",
						model: "claude-x",
						usage: {
							input: 1,
							output: 1,
							cacheRead: 0,
							cacheWrite: 0,
							totalTokens: 2,
							cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
						},
						stopReason: "toolUse",
						timestamp: 1700000000001,
					},
					{
						role: "toolResult",
						toolCallId: "toolu_01ABCdefGHIjklMNO|very-long",
						toolName: "read",
						content: [{ type: "text", text: "contents" }],
						isError: false,
						timestamp: 1700000000002,
					},
				],
			},
		});

		// `[DONE]` ends the response and is not an event.
		scenarios.done_sentinel = await run({
			raw: [
				`data: ${JSON.stringify({ choices: [{ finish_reason: "stop", delta: { content: "hi" } }] })}\n\n`,
				"data: [DONE]\n\n",
			],
			options: { apiKey: "test-key" },
		});

		// A response split at arbitrary offsets, including inside a multi-byte character.
		scenarios.chunked_body = await run({
			response: {
				raw: (() => {
					const text =
						`data: ${JSON.stringify({ choices: [{ finish_reason: null, delta: { content: "héllo" } }] })}\n\n` +
						`data: ${JSON.stringify({ choices: [{ finish_reason: "stop", delta: {} }] })}\n\n`;
					const bytes = new TextEncoder().encode(text);
					const chunks = [];
					for (let index = 0; index < bytes.length; index += 11) {
						chunks.push(bytes.slice(index, index + 11));
					}
					return chunks;
				})(),
			},
			options: { apiKey: "test-key" },
		});

		// Failures.
		scenarios.error_plain_body = await run({
			response: { status: 500, statusText: "Internal Server Error", raw: ["upstream exploded"] },
			options: { apiKey: "test-key" },
		});

		scenarios.error_json_body = await run({
			response: {
				status: 429,
				statusText: "Too Many Requests",
				raw: [JSON.stringify({ message: "rate limited" })],
			},
			options: { apiKey: "test-key" },
		});

		scenarios.error_empty_body = await run({
			response: { status: 503, statusText: "", raw: [] },
			options: { apiKey: "test-key" },
		});

		scenarios.unknown_finish_reason = await run({
			events: [{ choices: [{ finish_reason: "content_filter", delta: {} }] }],
			options: { apiKey: "test-key" },
		});

		scenarios.missing_terminal_event = await run({
			events: [{ choices: [{ finish_reason: null, delta: { content: "partial" } }] }],
			options: { apiKey: "test-key" },
		});

		scenarios.invalid_event = await run({
			raw: [`data: ${JSON.stringify({ no_choices: true })}\n\n`],
			options: { apiKey: "test-key" },
		});

		scenarios.missing_api_key = await run({ events: [], options: {} });

		return {
			fixedNow: FIXED_NOW,
			model,
			// Per scenario, the model members that differed from `model`. A scenario absent from the map
			// ran with the base model.
			modelOverrides: Object.fromEntries(
				Object.entries(scenarios)
					.filter(([, entry]) => entry.modelOverride)
					.map(([name, entry]) => [name, entry.modelOverride]),
			),
			context: baseContext,
			usage,
			scenarios,
		};
	} finally {
		Date.now = realNow;
		Object.defineProperty(performance, "now", {
			value: realPerformanceNow,
			configurable: true,
			writable: true,
		});
	}
}
