// Golden values for the OpenAI chat-completions adapter (api/openai-completions.ts).
//
// This adapter has two wire layers: the parameter object `buildParams` assembles and the request the
// official `openai` SDK builds around it. Both are recorded, because both are observable:
//
//   1. The request: the URL the SDK joins, the header list a `Headers` yields (safe to compare once
//      the SDK's own `x-stainless-*` telemetry is filtered, which is not the adapter's), and the body
//      text, whose member order is `buildParams`'s declaration order.
//   2. Every event, then the terminal message, including usage, the reasoning breakdown and cost.
//   3. The failures: a plain and a JSON error body, an empty body, a malformed event, a stream that
//      never sends `finish_reason`, an error payload mid-stream, and OpenRouter's empty-stop flag.
//
// The SDK adds `x-stainless-*` and `x-stainless-timeout` headers describing itself rather than the
// request, so the recording separates them (`sdkHeaderNames`); the Rust oracle asserts the set is
// exactly those names and compares everything else.

import { registerHooks } from "node:module";

// The provider imports workspace packages whose `exports` point at `dist/`, absent in a source
// checkout. Registered before the dynamic imports for that reason.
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
	const { stream, streamSimple } = await import(`${SOURCE}/api/openai-completions.ts`);
	const { normalizeContext } = await import(`${SOURCE}/utils/transcript.ts`);

	const realNow = Date.now;
	const realPerformanceNow = performance.now;
	Date.now = () => FIXED_NOW;
	Object.defineProperty(performance, "now", { value: () => 0, configurable: true, writable: true });

	try {
		const model = {
			id: "gpt-5",
			name: "GPT-5",
			api: "openai-completions",
			provider: "openai",
			baseUrl: "https://api.openai.com/v1",
			reasoning: false,
			input: ["text", "image"],
			cost: { input: 1, output: 2, cacheRead: 0.1, cacheWrite: 0 },
			contextWindow: 400000,
			maxTokens: 128000,
		};

		const baseContext = {
			messages: [{ role: "user", content: "Hello", timestamp: 1700000000000 }],
		};

		// `responses` scripts one reply per fetch call, so a retry scenario can answer twice.
		const respond = (responses) => {
			const calls = [];
			const encoder = new TextEncoder();
			const encoded = responses.map((response) => {
				const chunks = (response.chunks ?? []).map((chunk) =>
					typeof chunk === "string" ? encoder.encode(chunk) : chunk,
				);
				return { ...response, chunks, responseChunks: chunks.map((chunk) => Buffer.from(chunk).toString("base64")) };
			});
			let call = 0;
			const fetch = async (url, init) => {
				const headerEntries =
					init.headers instanceof Headers
						? [...init.headers.entries()]
						: Object.entries(init.headers ?? {});
				const scripted = encoded[Math.min(call, encoded.length - 1)];
				call += 1;
				calls.push({
					url: String(url),
					method: init.method,
					headers: Object.fromEntries(headerEntries),
					headerNames: headerEntries.map(([name]) => name),
					body: init.body === undefined ? null : JSON.parse(init.body),
					bodyText: init.body ?? null,
				});
				let index = 0;
				const status = scripted.status ?? 200;
				return {
					ok: status >= 200 && status < 300,
					status,
					statusText: scripted.statusText ?? "OK",
					headers: new Headers(scripted.headers ?? {}),
					text: async () => new TextDecoder().decode(Buffer.concat(scripted.chunks)),
					body: scripted.bodyless
						? null
						: {
								getReader() {
									return {
										async read() {
											if (index >= scripted.chunks.length) return { done: true, value: undefined };
											return { done: false, value: scripted.chunks[index++] };
										},
										releaseLock() {},
										async cancel() {},
									};
								},
							},
				};
			};
			return { fetch, calls, encoded };
		};

		const run = async ({
			events,
			raw,
			options = {},
			context = baseContext,
			simple = false,
			model_ = model,
			response,
			onResponse,
		}) => {
			const modelOverride = model_ === model ? null : model_;
			const chunks =
				raw !== undefined
					? raw
					: events !== undefined
						? events.map((event) => `data: ${JSON.stringify(event)}\n\n`)
						: response?.chunks ?? [];
			const scripted = response ? [{ ...response, chunks }] : [{ chunks }];
			const { fetch, calls, encoded } = respond(scripted);
			const optionsForRecord = JSON.parse(JSON.stringify(options ?? {}));
			const observedResponses = [];
			const eventStream = (simple ? streamSimple : stream)(
				model_,
				normalizeContext(context),
				{
					...options,
					fetch,
					...(onResponse ? { onResponse: (r) => observedResponses.push(JSON.parse(JSON.stringify(r))) } : {}),
				},
			);
			const observed = [];
			for await (const event of eventStream) observed.push(JSON.parse(JSON.stringify(event)));
			const result = await eventStream.result();
			return {
				request: calls[0] ?? null,
				requestCount: calls.length,
				responseChunks: encoded[0]?.responseChunks ?? [],
				options: optionsForRecord,
				context: JSON.parse(JSON.stringify(context)),
				simple,
				modelOverride: modelOverride === null ? null : JSON.parse(JSON.stringify(modelOverride)),
				responses: observedResponses,
				events: stripStacks(observed),
				eventTypes: observed.map((event) => event.type),
				result: stripStacks(JSON.parse(JSON.stringify(result))),
			};
		};

		const scenarios = {};

		// Text, then a tool call whose arguments arrive in two deltas, then `tool_calls`.
		scenarios.text_and_tool_call = await run({
			events: [
				{ id: "cmpl-1", model: "gpt-5", choices: [{ index: 0, delta: { content: "Hel" }, finish_reason: null }] },
				{ id: "cmpl-1", model: "gpt-5", choices: [{ index: 0, delta: { content: "lo" }, finish_reason: null }] },
				{
					id: "cmpl-1",
					model: "gpt-5",
					choices: [
						{
							index: 0,
							delta: {
								tool_calls: [
									{ index: 0, id: "call_abc123", type: "function", function: { name: "read", arguments: '{"pa' } },
								],
							},
							finish_reason: null,
						},
					],
				},
				{
					id: "cmpl-1",
					model: "gpt-5",
					choices: [{ index: 0, delta: { tool_calls: [{ index: 0, function: { arguments: 'th":"a.txt"}' } }] }, finish_reason: null }],
				},
				{
					id: "cmpl-1",
					model: "gpt-5",
					choices: [{ index: 0, delta: {}, finish_reason: "tool_calls" }],
					usage: { prompt_tokens: 12, completion_tokens: 7, total_tokens: 19 },
				},
			],
			options: { apiKey: "test-key", maxTokens: 100, temperature: 0.5 },
		});

		// Thinking from `reasoning_content`, then the answer, then a stop.
		scenarios.thinking_then_text = await run({
			events: [
				{ id: "cmpl-2", choices: [{ index: 0, delta: { reasoning_content: "Let me " }, finish_reason: null }] },
				{ id: "cmpl-2", choices: [{ index: 0, delta: { reasoning_content: "think." }, finish_reason: null }] },
				{ id: "cmpl-2", choices: [{ index: 0, delta: { content: "Answer" }, finish_reason: null }] },
				{ id: "cmpl-2", choices: [{ index: 0, delta: {}, finish_reason: "stop" }] },
			],
			options: { apiKey: "test-key" },
			model_: { ...model, reasoning: true },
		});

		// Two tool calls in one chunk, one of them continuing a call opened earlier by id only.
		scenarios.parallel_tool_calls = await run({
			events: [
				{
					id: "cmpl-3",
					choices: [
						{
							index: 0,
							delta: {
								tool_calls: [
									{ index: 0, id: "call_a", type: "function", function: { name: "read", arguments: "" } },
									{ index: 1, id: "call_b", type: "function", function: { name: "grep", arguments: '{"q":' } },
								],
							},
							finish_reason: null,
						},
					],
				},
				{
					id: "cmpl-3",
					choices: [
						{
							index: 0,
							delta: {
								tool_calls: [
									{ index: 0, function: { arguments: '{"path":"a"}' } },
									{ index: 1, function: { arguments: '"x"}' } },
								],
							},
							finish_reason: null,
						},
					],
				},
				{ id: "cmpl-3", choices: [{ index: 0, delta: {}, finish_reason: "tool_calls" }] },
			],
			options: { apiKey: "test-key" },
		});

		// The full request: prompt caching, a long retention tier, a forced tool choice, an effort and
		// sampling parameters, which are appended last.
		scenarios.full_options = await run({
			events: [{ id: "c", choices: [{ index: 0, delta: {}, finish_reason: "stop" }] }],
			options: {
				apiKey: "test-key",
				sessionId: "sess-9",
				cacheRetention: "long",
				maxTokens: 2048,
				temperature: 0.2,
				toolChoice: { type: "function", function: { name: "read" } },
				reasoningEffort: "high",
				samplingParams: { top_p: 1, seed: 3 },
				headers: { "x-custom": "1" },
			},
			model_: { ...model, reasoning: true },
		});

		// A tool declaration set with a strict schema and a strictness the provider cannot take.
		scenarios.tool_declarations = await run({
			events: [{ id: "c", choices: [{ index: 0, delta: {}, finish_reason: "stop" }] }],
			options: { apiKey: "test-key" },
			context: {
				systemPrompt: "You are pi.",
				tools: [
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
				messages: [{ role: "user", content: "Hello", timestamp: 1700000000000 }],
			},
			model_: { ...model, compat: { supportsStrictMode: true } },
		});

		// A grammar-constrained tool: the declaration is a `custom` tool and the streamed input
		// assembles into its one property.
		scenarios.grammar_tool = await run({
			events: [
				{
					id: "cmpl-g",
					choices: [
						{
							index: 0,
							delta: {
								tool_calls: [
									{ index: 0, id: "call_g", type: "custom", custom: { name: "shell", input: "ls" } },
								],
							},
							finish_reason: null,
						},
					],
				},
				{
					id: "cmpl-g",
					choices: [{ index: 0, delta: { tool_calls: [{ index: 0, custom: { input: " -l" } }] }, finish_reason: null }],
				},
				{ id: "cmpl-g", choices: [{ index: 0, delta: {}, finish_reason: "tool_calls" }] },
			],
			options: { apiKey: "test-key" },
			context: {
				systemPrompt: "s",
				tools: [
					{
						name: "shell",
						description: "Run a command",
						parameters: {
							type: "object",
							properties: { cmd: { type: "string" } },
							required: ["cmd"],
						},
						constrainedSampling: { type: "grammar", variants: { openai_lark: "start: /[^\\n]+/" } },
					},
				],
				messages: [{ role: "user", content: "go", timestamp: 1700000000000 }],
			},
			model_: { ...model, compat: { supportsOpenAIGrammarTools: true, supportsStrictMode: true } },
		});

		// A transcript with an image, a replayed thinking block, a tool call and a tool result with its
		// own image, which is re-sent in a following user message.
		scenarios.rich_transcript = await run({
			events: [{ id: "c", choices: [{ index: 0, delta: {}, finish_reason: "stop" }] }],
			options: { apiKey: "test-key" },
			context: {
				systemPrompt: "sys",
				messages: [
					{
						role: "user",
						content: [
							{ type: "text", text: "look" },
							{ type: "image", data: "AAAA", mimeType: "image/png" },
						],
						timestamp: 1700000000001,
					},
					{
						role: "assistant",
						content: [
							{ type: "thinking", thinking: "hmm", thinkingSignature: "reasoning_content" },
							{ type: "text", text: "Let me read." },
							{ type: "toolCall", id: "call_1", name: "read", arguments: { path: "a.txt" } },
						],
						api: "openai-completions",
						provider: "openai",
						model: "gpt-5",
						usage: {
							input: 1,
							output: 1,
							cacheRead: 0,
							cacheWrite: 0,
							totalTokens: 2,
							cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
						},
						stopReason: "toolUse",
						timestamp: 1700000000002,
					},
					{
						role: "toolResult",
						toolCallId: "call_1",
						toolName: "read",
						content: [
							{ type: "text", text: "contents" },
							{ type: "image", data: "BBBB", mimeType: "image/png" },
						],
						isError: false,
						timestamp: 1700000000003,
					},
				],
			},
		});

		// `reasoning_details` streamed as deltas merge into one signature entry; the text block stays
		// empty because the details carried no text.
		scenarios.reasoning_details = await run({
			events: [
				{
					id: "cmpl-rd",
					choices: [
						{
							index: 0,
							delta: {
								reasoning_details: [
									{ type: "reasoning.text", text: "a", id: "r1", format: "f", index: 0 },
								],
							},
							finish_reason: null,
						},
					],
				},
				{
					id: "cmpl-rd",
					choices: [{ index: 0, delta: { reasoning_details: [{ type: "reasoning.text", text: "b" }] }, finish_reason: null }],
				},
				{ id: "cmpl-rd", choices: [{ index: 0, delta: {}, finish_reason: "stop" }] },
			],
			options: { apiKey: "test-key" },
		});

		// Usage with a cache breakdown and a reasoning count, which cost is computed from.
		scenarios.usage_details = await run({
			events: [
				{
					id: "c",
					choices: [{ index: 0, delta: {}, finish_reason: "stop" }],
					usage: {
						prompt_tokens: 100,
						completion_tokens: 20,
						total_tokens: 120,
						prompt_tokens_details: { cached_tokens: 30, cache_write_tokens: 10 },
						completion_tokens_details: { reasoning_tokens: 5 },
					},
				},
			],
			options: { apiKey: "test-key" },
		});

		// OpenRouter's reported cost replaces the catalog total, and its native finish reason is
		// recorded on the message.
		scenarios.openrouter_cost = await run({
			events: [
				{
					id: "c",
					choices: [{ index: 0, delta: { content: "hi" }, finish_reason: "stop", native_finish_reason: "STOP" }],
					usage: { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15, cost: 0.002, is_byok: false },
				},
			],
			options: { apiKey: "test-key", sessionId: "sess-42" },
			model_: { ...model, provider: "openrouter", baseUrl: "https://openrouter.ai/api/v1" },
		});

		// An empty `stop` whose native reason is not a clean one becomes a retryable error.
		scenarios.openrouter_empty_stop = await run({
			events: [
				{ id: "c", choices: [{ index: 0, delta: {}, finish_reason: "stop", native_finish_reason: "MALFORMED_RESPONSE" }] },
			],
			options: { apiKey: "test-key" },
			model_: { ...model, provider: "openrouter", baseUrl: "https://openrouter.ai/api/v1" },
		});

		// Duplicate source: a second user message after tool results needs a bridging assistant turn.
		scenarios.requires_assistant = await run({
			events: [{ id: "c", choices: [{ index: 0, delta: {}, finish_reason: "stop" }] }],
			options: { apiKey: "test-key" },
			context: {
				messages: [
					{ role: "user", content: "go", timestamp: 1 },
					{
						role: "assistant",
						content: [{ type: "toolCall", id: "c1", name: "read", arguments: {} }],
						api: "openai-completions",
						provider: "openai",
						model: "gpt-5",
						usage: {
							input: 0,
							output: 0,
							cacheRead: 0,
							cacheWrite: 0,
							totalTokens: 0,
							cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
						},
						stopReason: "toolUse",
						timestamp: 2,
					},
					{
						role: "toolResult",
						toolCallId: "c1",
						toolName: "read",
						content: [{ type: "text", text: "x" }],
						isError: false,
						timestamp: 3,
					},
					{ role: "user", content: "next", timestamp: 4 },
				],
			},
			model_: { ...model, compat: { requiresAssistantAfterToolResult: true } },
		});

		// A Responses-API tool-call id with a pipe is sanitised and shortened for chat completions.
		scenarios.piped_tool_call_id = await run({
			events: [{ id: "c", choices: [{ index: 0, delta: {}, finish_reason: "stop" }] }],
			options: { apiKey: "test-key" },
			context: {
				messages: [
					{ role: "user", content: "go", timestamp: 1 },
					{
						role: "assistant",
						content: [
							{
								type: "toolCall",
								id: "call_abc|item_very/long+id=with/specials/and/more/of/them",
								name: "read",
								arguments: {},
							},
						],
						api: "openai-responses",
						provider: "openai",
						model: "gpt-5",
						usage: {
							input: 0,
							output: 0,
							cacheRead: 0,
							cacheWrite: 0,
							totalTokens: 0,
							cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
						},
						stopReason: "toolUse",
						timestamp: 2,
					},
					{
						role: "toolResult",
						toolCallId: "call_abc|item_very/long+id=with/specials/and/more/of/them",
						toolName: "read",
						content: [{ type: "text", text: "x" }],
						isError: false,
						timestamp: 3,
					},
				],
			},
		});

		// Anthropic-style cache markers, which only an OpenRouter-hosted Anthropic model gets.
		scenarios.cache_control = await run({
			events: [{ id: "c", choices: [{ index: 0, delta: {}, finish_reason: "stop" }] }],
			options: { apiKey: "test-key", cacheRetention: "long" },
			context: {
				systemPrompt: "sys",
				tools: [
					{
						name: "read",
						description: "Read",
						parameters: { type: "object", properties: { p: { type: "string" } }, required: ["p"] },
					},
				],
				messages: [{ role: "user", content: "Hello", timestamp: 1 }],
			},
			model_: {
				...model,
				id: "anthropic/claude-sonnet",
				provider: "openrouter",
				baseUrl: "https://openrouter.ai/api/v1",
			},
		});

		// `streamSimple` on a model with a thinking-level map sends `reasoning_effort`; on a model
		// without one and with `off` hidden it sends nothing.
		scenarios.simple_effort = await run({
			events: [{ id: "c", choices: [{ index: 0, delta: {}, finish_reason: "stop" }] }],
			options: { apiKey: "test-key", reasoning: "medium", maxTokens: 50 },
			simple: true,
			model_: {
				...model,
				reasoning: true,
				thinkingLevelMap: { off: "none", low: "low", medium: "medium", high: "high" },
			},
		});

		// `streamSimple` clamps `maxTokens` against the *estimated* input size, so a small context
		// window makes that estimate visible in the body. Without such a scenario the oracle cannot
		// see the estimate at all: with a 400000-token window the clamp never binds, and a port that
		// passed 0 as the estimate would produce an identical body.
		scenarios.simple_clamped = await run({
			events: [{ id: "c", choices: [{ index: 0, delta: {}, finish_reason: "stop" }] }],
			options: { apiKey: "test-key" },
			simple: true,
			model_: { ...model, contextWindow: 8000, maxTokens: 4000 },
			context: {
				messages: [{ role: "user", content: "a".repeat(10000), timestamp: 1700000000000 }],
			},
		});

		scenarios.simple_off = await run({
			events: [{ id: "c", choices: [{ index: 0, delta: {}, finish_reason: "stop" }] }],
			options: { apiKey: "test-key", reasoning: "high" },
			simple: true,
			model_: {
				...model,
				reasoning: true,
				thinkingLevelMap: { high: null, medium: "medium" },
			},
		});

		// Thinking formats: `deepseek` sends `thinking` plus `reasoning_effort`, `openrouter` a nested
		// `reasoning.effort`, `chat-template` its variable map.
		scenarios.deepseek_thinking = await run({
			events: [{ id: "c", choices: [{ index: 0, delta: {}, finish_reason: "stop" }] }],
			options: { apiKey: "test-key", reasoningEffort: "high" },
			model_: {
				...model,
				provider: "deepseek",
				baseUrl: "https://api.deepseek.com",
				reasoning: true,
			},
		});

		scenarios.chat_template_thinking = await run({
			events: [{ id: "c", choices: [{ index: 0, delta: {}, finish_reason: "stop" }] }],
			options: { apiKey: "test-key", reasoningEffort: "medium", thinkingBudgets: { medium: 4000 } },
			model_: {
				...model,
				provider: "local",
				baseUrl: "https://local.example/v1",
				reasoning: true,
				compat: {
					thinkingFormat: "chat-template",
					chatTemplateKwargs: {
						enable_thinking: { $var: "thinking.enabled" },
						budget: { $var: "thinking.budget" },
						effort: { $var: "thinking.level", omitWhenOff: true },
					},
				},
			},
		});

		// A budget field capped so an answer still fits under `max_completion_tokens`.
		scenarios.thinking_budget = await run({
			events: [{ id: "c", choices: [{ index: 0, delta: {}, finish_reason: "stop" }] }],
			options: { apiKey: "test-key", reasoningEffort: "high", maxTokens: 8000 },
			model_: {
				...model,
				provider: "local",
				baseUrl: "https://local.example/v1",
				reasoning: true,
				compat: { supportsThinkingTokenBudget: true },
			},
		});

		// A URL with a double trailing slash keeps it, which is the SDK's concatenation rule.
		scenarios.trailing_slashes = await run({
			events: [{ id: "c", choices: [{ index: 0, delta: {}, finish_reason: "stop" }] }],
			options: { apiKey: "test-key" },
			model_: { ...model, baseUrl: "https://gateway.example/openai//" },
		});

		// A body split at arbitrary byte offsets, including inside a multi-byte character.
		scenarios.chunked_body = await run({
			response: {
				chunks: (() => {
					const text =
						`data: ${JSON.stringify({ id: "c", choices: [{ index: 0, delta: { content: "héllo" }, finish_reason: null }] })}\n\n` +
						`data: ${JSON.stringify({ id: "c", choices: [{ index: 0, delta: {}, finish_reason: "stop" }] })}\n\n`;
					const bytes = new TextEncoder().encode(text);
					const chunks = [];
					for (let index = 0; index < bytes.length; index += 11) chunks.push(bytes.slice(index, index + 11));
					return chunks;
				})(),
			},
			options: { apiKey: "test-key" },
		});

		// Failures.
		scenarios.error_plain_body = await run({
			response: { status: 500, statusText: "Internal Server Error", chunks: ["upstream exploded"] },
			options: { apiKey: "test-key" },
		});

		scenarios.error_json_body = await run({
			response: {
				status: 429,
				statusText: "Too Many Requests",
				chunks: [JSON.stringify({ error: { message: "rate limited", type: "x" } })],
			},
			options: { apiKey: "test-key" },
		});

		scenarios.error_empty_body = await run({
			response: { status: 503, statusText: "", chunks: [] },
			options: { apiKey: "test-key" },
		});

		scenarios.error_mid_stream = await run({
			raw: [
				`data: ${JSON.stringify({ id: "c", choices: [{ index: 0, delta: { content: "x" }, finish_reason: null }] })}\n\n`,
				`data: ${JSON.stringify({ error: { message: "boom", code: "x" } })}\n\n`,
			],
			options: { apiKey: "test-key" },
		});

		scenarios.malformed_event = await run({
			raw: ["data: {not json\n\n"],
			options: { apiKey: "test-key" },
		});

		scenarios.missing_finish_reason = await run({
			events: [{ id: "c", choices: [{ index: 0, delta: { content: "partial" }, finish_reason: null }] }],
			options: { apiKey: "test-key" },
		});

		scenarios.unknown_finish_reason = await run({
			events: [{ id: "c", choices: [{ index: 0, delta: {}, finish_reason: "content_filter" }] }],
			options: { apiKey: "test-key" },
		});

		scenarios.missing_api_key = await run({ events: [], options: {} });

		return {
			fixedNow: FIXED_NOW,
			model,
			modelOverrides: Object.fromEntries(
				Object.entries(scenarios)
					.filter(([, entry]) => entry.modelOverride)
					.map(([name, entry]) => [name, entry.modelOverride]),
			),
			context: baseContext,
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
