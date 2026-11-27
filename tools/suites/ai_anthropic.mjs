// Golden values for the Anthropic Messages adapter (api/anthropic-messages.ts).
//
// This adapter talks through the official `@anthropic-ai/sdk`, so two wire layers are observable and
// both are recorded:
//
//   1. The request the SDK built: the URL (`/v1/messages?beta=true`), the sorted header list (the SDK
//      adds `anthropic-version`, `x-stainless-*`, `anthropic-dangerous-direct-browser-access` and the
//      `anthropic-beta` line, and the adapter's `x-api-key` / `authorization`), and the body text,
//      whose member order is `buildParams`'s assignment order.
//   2. Every event and the terminal message. Anthropic's stream is unlike the OpenAI-shaped ones:
//      `message_start` / `message_delta` carry usage, `content_block_*` carry block state, and the
//      tool call's arguments arrive as `input_json_delta` fragments.
//   3. The failures: a plain, a JSON and an empty error body, an `event: error` frame, a stream that
//      ends before `message_stop`, a malformed event, an unknown stop reason and a refusal.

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
	const { stream, streamSimple } = await import(`${SOURCE}/api/anthropic-messages.ts`);
	const { normalizeContext } = await import(`${SOURCE}/utils/transcript.ts`);

	const realNow = Date.now;
	const realPerformanceNow = performance.now;
	Date.now = () => FIXED_NOW;
	Object.defineProperty(performance, "now", { value: () => 0, configurable: true, writable: true });

	// One SSE frame. Anthropic types the event twice: in the `event:` line and in `data.type`.
	const frame = (event) => `event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`;

	const messageStart = (usage = { input_tokens: 10, output_tokens: 1, cache_read_input_tokens: 3 }) => ({
		type: "message_start",
		message: {
			id: "msg_01",
			type: "message",
			role: "assistant",
			model: "claude-sonnet-4-5",
			content: [],
			stop_reason: null,
			stop_sequence: null,
			usage,
		},
	});

	try {
		const model = {
			id: "claude-sonnet-4-5",
			name: "Claude Sonnet 4.5",
			api: "anthropic-messages",
			provider: "anthropic",
			baseUrl: "https://api.anthropic.com",
			reasoning: false,
			input: ["text", "image"],
			cost: { input: 3, output: 15, cacheRead: 0.3, cacheWrite: 3.75 },
			contextWindow: 200000,
			maxTokens: 64000,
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
				const headerEntries =
					init.headers instanceof Headers ? [...init.headers.entries()] : Object.entries(init.headers ?? {});
				calls.push({
					url: String(url),
					method: init.method,
					headers: Object.fromEntries(headerEntries),
					headerNames: headerEntries.map(([name]) => name),
					bodyText: init.body ?? null,
				});
				let index = 0;
				return {
					ok: status >= 200 && status < 300,
					status,
					statusText,
					headers: new Headers(headers),
					text: async () => new TextDecoder().decode(Buffer.concat(encoded.map((chunk) => Buffer.from(chunk)))),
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

		const run = async ({ frames, raw, options = {}, context = baseContext, response, simple = false, model_ = model }) => {
			const modelOverride = model_ === model ? null : model_;
			const scripted = response ?? {};
			const chunks =
				raw !== undefined
					? raw
					: frames !== undefined
						? frames.map((event) => (typeof event === "string" ? event : frame(event)))
						: (scripted.raw ?? []);
			const { fetch, calls, responseChunks } = respond(chunks, scripted);
			const optionsForRecord = JSON.parse(JSON.stringify(options ?? {}));
			const record = {
				requestCount: 0,
				requests: [],
				responseChunks,
				options: optionsForRecord,
				context: JSON.parse(JSON.stringify(context)),
				simple,
				modelOverride: modelOverride === null ? null : JSON.parse(JSON.stringify(modelOverride)),
				events: [],
				eventTypes: [],
				result: null,
				thrown: null,
			};
			let eventStream;
			try {
				eventStream = (simple ? streamSimple : stream)(model_, normalizeContext(context), { ...options, fetch });
			} catch (error) {
				// `streamSimple` checks the key before it builds a stream, so that failure is a throw.
				record.thrown = { name: error.name, message: error.message };
				return record;
			}
			const observed = [];
			for await (const event of eventStream) observed.push(JSON.parse(JSON.stringify(event)));
			const result = await eventStream.result();
			// `requests` is the only request field; see the note on the other record path above.
			record.requestCount = calls.length;
			record.requests = calls;
			record.events = stripStacks(observed);
			record.eventTypes = observed.map((event) => event.type);
			record.result = stripStacks(JSON.parse(JSON.stringify(result)));
			return record;
		};

		// A pass list, for the paths that make more than one request: the response for call `n` is
		// `specs[min(n, specs.length - 1)]`, and each pass has its own scripted fetch and stream.
		const runPasses = async ({ passes, contexts, options = {}, model_ = model, simple = false }) => {
			const record = {
				requestCount: 0,
				requests: [],
				responseChunks: null,
				passes: [],
				contexts: JSON.parse(JSON.stringify(contexts)),
				options: JSON.parse(JSON.stringify(options)),
				context: JSON.parse(JSON.stringify(contexts[0])),
				simple,
				modelOverride: model_ === model ? null : JSON.parse(JSON.stringify(model_)),
				events: [],
				eventTypes: [],
				result: null,
				thrown: null,
			};
			for (const [passIndex, specs] of passes.entries()) {
				const calls = [];
				const prepared = specs.map((spec) => {
					const encoder = new TextEncoder();
					return {
						...spec,
						encoded: (spec.raw ?? []).map((chunk) =>
							typeof chunk === "string" ? encoder.encode(chunk) : chunk,
						),
					};
				});
				record.passes.push({
					responses: specs.map((spec) => ({
						status: spec.status ?? 200,
						statusText: spec.statusText ?? "OK",
						chunks: (spec.raw ?? []).map((chunk) =>
							typeof chunk === "string"
								? Buffer.from(chunk).toString("base64")
								: Buffer.from(chunk).toString("base64"),
						),
					})),
				});
				const fetch = async (url, init) => {
					const headerEntries =
						init.headers instanceof Headers ? [...init.headers.entries()] : Object.entries(init.headers ?? {});
					calls.push({
						url: String(url),
						method: init.method,
						headers: Object.fromEntries(headerEntries),
						headerNames: headerEntries.map(([name]) => name),
						bodyText: init.body ?? null,
					});
					const spec = prepared[Math.min(calls.length - 1, prepared.length - 1)];
					let cursor = 0;
					return {
						ok: (spec.status ?? 200) >= 200 && (spec.status ?? 200) < 300,
						status: spec.status ?? 200,
						statusText: spec.statusText ?? "OK",
						headers: new Headers(spec.headers ?? {}),
						text: async () =>
							new TextDecoder().decode(Buffer.concat(spec.encoded.map((chunk) => Buffer.from(chunk)))),
						body: {
							getReader() {
								return {
									async read() {
										if (cursor >= spec.encoded.length) return { done: true, value: undefined };
										return { done: false, value: spec.encoded[cursor++] };
									},
									releaseLock() {},
									async cancel() {},
								};
							},
						},
					};
				};
				let eventStream;
				try {
					eventStream = (simple ? streamSimple : stream)(model_, normalizeContext(contexts[passIndex]), {
						...options,
						fetch,
					});
				} catch (error) {
					record.thrown = { name: error.name, message: error.message };
					return record;
				}
				const observed = [];
				for await (const event of eventStream) observed.push(JSON.parse(JSON.stringify(event)));
				const result = await eventStream.result();
				record.requests.push(...calls);
				record.events = stripStacks(observed);
				record.eventTypes = observed.map((event) => event.type);
				record.result = stripStacks(JSON.parse(JSON.stringify(result)));
			}
			// `requests` is the only request field. A duplicate `request` (an alias for requests[0])
			// was removed: every scenario carried both, and tampering the one the oracle does not read
			// looked like a weak oracle. One shape, one thing to tamper.
			record.requestCount = record.requests.length;
			return record;
		};

		const scenarios = {};

		// Text, then a tool call whose arguments arrive in two `input_json_delta` fragments.
		scenarios.text_and_tool_call = await run({
			frames: [
				messageStart(),
				{ type: "content_block_start", index: 0, content_block: { type: "text", text: "" } },
				{ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "Hel" } },
				{ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "lo" } },
				{ type: "content_block_stop", index: 0 },
				{
					type: "content_block_start",
					index: 1,
					content_block: { type: "tool_use", id: "toolu_01", name: "read", input: {} },
				},
				{ type: "content_block_delta", index: 1, delta: { type: "input_json_delta", partial_json: '{"pa' } },
				{ type: "content_block_delta", index: 1, delta: { type: "input_json_delta", partial_json: 'th":"a.txt"}' } },
				{ type: "content_block_stop", index: 1 },
				{
					type: "message_delta",
					delta: { stop_reason: "tool_use", stop_sequence: null },
					usage: { output_tokens: 7 },
				},
				{ type: "message_stop" },
			],
			options: { apiKey: "test-key", maxTokens: 100, temperature: 0.5 },
		});

		// Thinking with a signature, then the answer.
		scenarios.thinking_then_text = await run({
			frames: [
				messageStart(),
				{ type: "content_block_start", index: 0, content_block: { type: "thinking", thinking: "", signature: "" } },
				{ type: "content_block_delta", index: 0, delta: { type: "thinking_delta", thinking: "Let me " } },
				{ type: "content_block_delta", index: 0, delta: { type: "thinking_delta", thinking: "think." } },
				{ type: "content_block_delta", index: 0, delta: { type: "signature_delta", signature: "sig-abc" } },
				{ type: "content_block_stop", index: 0 },
				{ type: "content_block_start", index: 1, content_block: { type: "text", text: "" } },
				{ type: "content_block_delta", index: 1, delta: { type: "text_delta", text: "Answer" } },
				{ type: "content_block_stop", index: 1 },
				{ type: "message_delta", delta: { stop_reason: "end_turn", stop_sequence: null }, usage: { output_tokens: 9 } },
				{ type: "message_stop" },
			],
			options: { apiKey: "test-key", thinkingEnabled: true },
			model_: { ...model, reasoning: true },
		});

		// A redacted thinking block carries its opaque payload instead of text.
		scenarios.redacted_thinking = await run({
			frames: [
				messageStart(),
				{ type: "content_block_start", index: 0, content_block: { type: "redacted_thinking", data: "opaque-payload" } },
				{ type: "content_block_stop", index: 0 },
				{ type: "content_block_start", index: 1, content_block: { type: "text", text: "Visible" } },
				{ type: "content_block_stop", index: 1 },
				{ type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 3 } },
				{ type: "message_stop" },
			],
			options: { apiKey: "test-key" },
			model_: { ...model, reasoning: true },
		});

		// `ping` and an unknown event type are skipped; `content_block_start` with text omitted starts
		// an empty block.
		scenarios.ping_and_unknown_event = await run({
			frames: [
				messageStart(),
				`event: ping\ndata: ${JSON.stringify({ type: "ping" })}\n\n`,
				{ type: "content_block_start", index: 0, content_block: { type: "text" } },
				`event: something_new\ndata: ${JSON.stringify({ type: "something_new", index: 0 })}\n\n`,
				{ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "hi" } },
				{ type: "content_block_stop", index: 0 },
				{ type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 1 } },
				{ type: "message_stop" },
			],
			options: { apiKey: "test-key" },
		});

		// Usage: cache read/write, the 1h split and the reasoning subset, all priced.
		scenarios.usage_cache = await run({
			frames: [
				messageStart({
					input_tokens: 100,
					output_tokens: 1,
					cache_read_input_tokens: 30,
					cache_creation_input_tokens: 10,
					cache_creation: { ephemeral_1h_input_tokens: 4 },
				}),
				{ type: "content_block_start", index: 0, content_block: { type: "text", text: "" } },
				{ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "ok" } },
				{ type: "content_block_stop", index: 0 },
				{
					type: "message_delta",
					delta: { stop_reason: "end_turn" },
					usage: {
						output_tokens: 20,
						cache_read_input_tokens: 31,
						cache_creation_input_tokens: 11,
						cache_creation: { ephemeral_1h_input_tokens: 5 },
						output_tokens_details: { thinking_tokens: 6 },
					},
				},
				{ type: "message_stop" },
			],
			options: { apiKey: "test-key" },
		});

		// The full request: prompt caching with a session, a forced tool choice, adaptive-thinking
		// effort, metadata, a temperature and a custom header.
		scenarios.full_options = await run({
			frames: [
				messageStart(),
				{ type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 1 } },
				{ type: "message_stop" },
			],
			options: {
				apiKey: "test-key",
				sessionId: "sess-9",
				cacheRetention: "long",
				maxTokens: 2048,
				temperature: 0.2,
				toolChoice: { type: "tool", name: "read" },
				thinkingEnabled: true,
				effort: "medium",
				thinkingDisplay: "omitted",
				metadata: { user_id: "user-1", ignored: true },
				headers: { "x-custom": "1" },
			},
			context: {
				systemPrompt: "You are pi.",
				tools: [
					{
						name: "read",
						description: "Read a file",
						parameters: {
							type: "object",
							properties: { path: { type: "string" } },
							required: ["path"],
						},
					},
				],
				messages: [{ role: "user", content: "Hello", timestamp: 1700000000000 }],
			},
			model_: { ...model, reasoning: true, compat: { forceAdaptiveThinking: true } },
		});

		// A Claude Code OAuth token: bearer auth, the CLI headers, the identity system prompt, and the
		// tool name rewritten to the Claude Code casing on the way out and back. The token is built
		// from parts so the source does not carry a literal that a secret scanner would match.
		scenarios.oauth = await run({
			frames: [
				messageStart(),
				{ type: "content_block_start", index: 0, content_block: { type: "tool_use", id: "toolu_02", name: "Bash", input: {} } },
				{ type: "content_block_delta", index: 0, delta: { type: "input_json_delta", partial_json: '{"command":"ls"}' } },
				{ type: "content_block_stop", index: 0 },
				{ type: "message_delta", delta: { stop_reason: "tool_use" }, usage: { output_tokens: 5 } },
				{ type: "message_stop" },
			],
			options: { apiKey: `sk-ant-${"oat"}-123`, maxTokens: 100 },
			context: {
				systemPrompt: "You are pi.",
				tools: [
					{
						name: "bash",
						description: "Run a command",
						parameters: { type: "object", properties: { command: { type: "string" } }, required: ["command"] },
					},
				],
				messages: [{ role: "user", content: "go", timestamp: 1700000000000 }],
			},
		});

		// Copilot: bearer auth through the SDK's `authToken`, plus its dynamic request headers.
		scenarios.copilot = await run({
			frames: [
				messageStart(),
				{ type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 1 } },
				{ type: "message_stop" },
			],
			options: { apiKey: "copilot-token" },
			model_: {
				...model,
				provider: "github-copilot",
				baseUrl: "https://api.githubcopilot.com",
			},
		});

		// Tool declarations: a strict schema, one the Anthropic strict set rejects, and the cache marker
		// on the last declaration.
		scenarios.tool_declarations = await run({
			frames: [
				messageStart(),
				{ type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 1 } },
				{ type: "message_stop" },
			],
			options: { apiKey: "test-key", cacheRetention: "short" },
			context: {
				systemPrompt: "s",
				tools: [
					{
						name: "read",
						description: "Read",
						parameters: { type: "object", properties: { p: { type: "string" } }, required: ["p"] },
						constrainedSampling: { type: "json_schema", strict: "prefer" },
					},
					{
						name: "count",
						description: "Count",
						parameters: {
							type: "object",
							properties: { n: { type: "number", minimum: 1 } },
							required: ["n"],
						},
						constrainedSampling: { type: "json_schema", strict: "prefer" },
					},
				],
				messages: [{ role: "user", content: "go", timestamp: 1700000000000 }],
			},
			model_: { ...model, compat: { supportsStrictTools: true } },
		});

		// A tool whose strict schema is required but impossible fails before a request is sent.
		scenarios.strict_impossible = await run({
			frames: [],
			options: { apiKey: "test-key" },
			context: {
				systemPrompt: "s",
				tools: [
					{
						name: "count",
						description: "Count",
						parameters: { type: "object", properties: { n: { type: "number", minimum: 1 } }, required: ["n"] },
						constrainedSampling: { type: "json_schema", strict: "require" },
					},
				],
				messages: [{ role: "user", content: "go", timestamp: 1700000000000 }],
			},
			model_: { ...model, compat: { supportsStrictTools: true } },
		});

		// A transcript with an image, a signed thinking block from a different model (dropped), a tool
		// call and an error tool result holding an image (split out after the results).
		scenarios.rich_transcript = await run({
			frames: [
				messageStart(),
				{ type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 1 } },
				{ type: "message_stop" },
			],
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
							{ type: "thinking", thinking: "hmm", thinkingSignature: "sig-1" },
							{ type: "text", text: "Let me read." },
							{ type: "toolCall", id: "toolu_1", name: "read", arguments: { path: "a.txt" } },
						],
						api: "anthropic-messages",
						provider: "anthropic",
						model: "claude-sonnet-4-5",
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
						role: "assistant",
						content: [
							{ type: "thinking", thinking: "other", thinkingSignature: "sig-2" },
							{ type: "toolCall", id: "toolu_2", name: "read", arguments: { path: "b.txt" } },
						],
						api: "anthropic-messages",
						provider: "anthropic",
						model: "some-other-model",
						usage: {
							input: 1,
							output: 1,
							cacheRead: 0,
							cacheWrite: 0,
							totalTokens: 2,
							cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
						},
						stopReason: "toolUse",
						timestamp: 1700000000003,
					},
					{
						role: "toolResult",
						toolCallId: "toolu_1",
						toolName: "read",
						content: [
							{ type: "text", text: "failed" },
							{ type: "image", data: "BBBB", mimeType: "image/png" },
						],
						isError: true,
						timestamp: 1700000000004,
					},
				],
			},
		});

		// A mid-conversation system message with a tool change, for a model that accepts both natively.
		scenarios.mid_convo_tools = await run({
			frames: [
				messageStart(),
				{ type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 1 } },
				{ type: "message_stop" },
			],
			options: { apiKey: "test-key" },
			context: {
				messages: [
					{
						role: "system",
						content: "base",
						toolsAdded: [
							{ name: "read", description: "Read", parameters: { type: "object", properties: {} } },
						],
						timestamp: 0,
					},
					{ role: "user", content: "go", timestamp: 1 },
					{
						role: "system",
						content: "note",
						toolsRemoved: [{ name: "read" }],
						toolsAdded: [
							{ name: "grep", description: "Search", parameters: { type: "object", properties: {} } },
						],
						timestamp: 2,
					},
					{ role: "user", content: "next", timestamp: 3 },
				],
			},
			model_: {
				...model,
				compat: { supportsMidConvoSystemMessages: true, supportsMidConvoToolChanges: true },
			},
		});

		// Managed effort: the thinking block is adaptive and every effort change is an inline
		// `output_config` system message.
		scenarios.effort_markers = await run({
			frames: [
				messageStart(),
				{ type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 1 } },
				{ type: "message_stop" },
			],
			options: { apiKey: "test-key", effort: "low" },
			context: {
				messages: [
					{ role: "user", content: "go", timestamp: 1 },
					{
						role: "assistant",
						content: [{ type: "text", text: "hi" }],
						api: "anthropic-messages",
						provider: "anthropic",
						model: "claude-sonnet-4-5",
						providerThinkingLevel: "high",
						usage: {
							input: 1,
							output: 1,
							cacheRead: 0,
							cacheWrite: 0,
							totalTokens: 2,
							cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
						},
						stopReason: "stop",
						timestamp: 2,
					},
					{ role: "user", content: "next", timestamp: 3 },
				],
			},
			model_: { ...model, reasoning: true, compat: { supportsMidConvoEffort: true } },
		});

		// Allowed fallback models become `fallbacks` and the server-side fallback beta; a `fallback`
		// content block before any output is skipped and the answering model is recorded.
		scenarios.fallbacks = await run({
			frames: [
				{
					type: "message_start",
					message: {
						id: "msg_02",
						type: "message",
						role: "assistant",
						model: "claude-haiku-4-5",
						content: [],
						stop_reason: null,
						stop_sequence: null,
						usage: { input_tokens: 5, output_tokens: 1 },
					},
				},
				{ type: "content_block_start", index: 0, content_block: { type: "fallback", from: "claude-sonnet-4-5" } },
				{ type: "content_block_start", index: 0, content_block: { type: "text", text: "" } },
				{ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "ok" } },
				{ type: "content_block_stop", index: 0 },
				{ type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 2 } },
				{ type: "message_stop" },
			],
			options: { apiKey: "test-key" },
			model_: {
				...model,
				compat: {
					allowedFallbackModels: [
						{
							provider: "anthropic",
							model: "claude-haiku-4-5",
							cost: { input: 1, output: 5, cacheRead: 0.1, cacheWrite: 1.25 },
						},
					],
				},
			},
		});

		// `streamSimple` with reasoning on a budget-based model: the budget is derived and clamped.
		scenarios.simple_thinking = await run({
			frames: [
				messageStart(),
				{ type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 1 } },
				{ type: "message_stop" },
			],
			options: { apiKey: "test-key", reasoning: "medium", maxTokens: 4000 },
			simple: true,
			model_: { ...model, reasoning: true },
		});

		// `streamSimple` without reasoning sends `thinkingEnabled: false`, which disables the
		// thinking block rather than sending a budget.
		scenarios.simple_no_thinking = await run({
			frames: [
				messageStart(),
				{ type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 1 } },
				{ type: "message_stop" },
			],
			options: { apiKey: "test-key" },
			simple: true,
			model_: { ...model, reasoning: true },
		});

		// `streamSimple` on an adaptive-thinking model maps the level onto an effort.
		scenarios.simple_adaptive = await run({
			frames: [
				messageStart(),
				{ type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 1 } },
				{ type: "message_stop" },
			],
			options: { apiKey: "test-key", reasoning: "high" },
			simple: true,
			model_: {
				...model,
				reasoning: true,
				thinkingLevelMap: { xhigh: "xhigh", high: "high" },
				compat: { forceAdaptiveThinking: true },
			},
		});

		// `streamSimple` without a key throws before any stream exists.
		scenarios.simple_missing_api_key = await run({ frames: [], options: {}, simple: true });

		// A base URL with a trailing slash keeps the SDK's one dropped slash.
		scenarios.trailing_slash = await run({
			frames: [
				messageStart(),
				{ type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 1 } },
				{ type: "message_stop" },
			],
			options: { apiKey: "test-key" },
			model_: { ...model, baseUrl: "https://api.anthropic.com/" },
		});

		// A body split at arbitrary byte offsets, including inside a multi-byte character.
		scenarios.chunked_body = await run({
			raw: (() => {
				const text = frame(messageStart()) + frame({ type: "content_block_start", index: 0, content_block: { type: "text", text: "" } }) +
					frame({ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "héllo" } }) +
					frame({ type: "content_block_stop", index: 0 }) +
					frame({ type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 2 } }) +
					frame({ type: "message_stop" });
				const bytes = new TextEncoder().encode(text);
				const chunks = [];
				for (let index = 0; index < bytes.length; index += 11) chunks.push(bytes.slice(index, index + 11));
				return chunks;
			})(),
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
				raw: [JSON.stringify({ type: "error", error: { type: "rate_limit_error", message: "rate limited" } })],
			},
			options: { apiKey: "test-key" },
		});

		scenarios.error_empty_body = await run({
			response: { status: 503, statusText: "", raw: [] },
			options: { apiKey: "test-key" },
		});

		scenarios.error_event = await run({
			frames: [
				messageStart(),
				`event: error\ndata: ${JSON.stringify({ type: "error", error: { type: "overloaded_error", message: "Overloaded" } })}\n\n`,
			],
			options: { apiKey: "test-key" },
		});

		scenarios.missing_message_stop = await run({
			frames: [
				messageStart(),
				{ type: "content_block_start", index: 0, content_block: { type: "text", text: "" } },
				{ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "partial" } },
				{ type: "content_block_stop", index: 0 },
				{ type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 2 } },
			],
			options: { apiKey: "test-key" },
		});

		scenarios.missing_stop_reason = await run({
			frames: [messageStart(), { type: "message_stop" }],
			options: { apiKey: "test-key" },
		});

		scenarios.malformed_event = await run({
			raw: ["event: message_start\ndata: {not json\n\n"],
			options: { apiKey: "test-key" },
		});

		scenarios.unknown_stop_reason = await run({
			frames: [
				messageStart(),
				{ type: "message_delta", delta: { stop_reason: "something_new" }, usage: { output_tokens: 1 } },
				{ type: "message_stop" },
			],
			options: { apiKey: "test-key" },
		});

		scenarios.refusal = await run({
			frames: [
				messageStart(),
				{ type: "content_block_start", index: 0, content_block: { type: "text", text: "" } },
				{ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "I cannot." } },
				{ type: "content_block_stop", index: 0 },
				{
					type: "message_delta",
					delta: { stop_reason: "refusal", stop_details: { explanation: "policy" } },
					usage: { output_tokens: 3 },
				},
				{ type: "message_stop" },
			],
			options: { apiKey: "test-key" },
		});

		scenarios.missing_api_key = await run({ frames: [], options: {} });

		// OpenRouter: session affinity as `x-session-id`, and the billed cost it reports.
		scenarios.openrouter = await run({
			frames: [
				messageStart({ input_tokens: 20, output_tokens: 1, cache_read_input_tokens: 0 }),
				{ type: "content_block_start", index: 0, content_block: { type: "text", text: "" } },
				{ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "ok" } },
				{ type: "content_block_stop", index: 0 },
				{
					type: "message_delta",
					delta: { stop_reason: "end_turn" },
					usage: { output_tokens: 5, cost: 0.0025, is_byok: false },
				},
				{ type: "message_stop" },
			],
			options: { apiKey: "test-key", sessionId: "sess-or" },
			model_: {
				...model,
				provider: "openrouter",
				baseUrl: "https://openrouter.ai/api/v1",
				compat: { supportsMessageThreads: false },
			},
		});

		// Two requests in one session: the first creates a thread and the second continues it,
		// sending only the new message and neither `system` nor `tools`.
		scenarios.thread_continue = await runPasses({
			passes: [
				[
					{
						raw: [
							frame(messageStart()),
							frame({ type: "content_block_start", index: 0, content_block: { type: "text", text: "" } }),
							frame({ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "Hi" } }),
							frame({ type: "content_block_stop", index: 0 }),
							frame({ type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 1 } }),
							frame({ type: "message_stop" }),
						],
					},
				],
				[
					{
						raw: [
							frame({ ...messageStart(), message: { ...messageStart().message, id: "msg_02" } }),
							frame({ type: "content_block_start", index: 0, content_block: { type: "text", text: "" } }),
							frame({ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "Again" } }),
							frame({ type: "content_block_stop", index: 0 }),
							frame({ type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 1 } }),
							frame({ type: "message_stop" }),
						],
					},
				],
			],
			contexts: [
				{ systemPrompt: "be brief", messages: [{ role: "user", content: "Hello", timestamp: 1700000000000 }] },
				{
					systemPrompt: "be brief",
					messages: [
						{ role: "user", content: "Hello", timestamp: 1700000000000 },
						{
							role: "assistant",
							content: [{ type: "text", text: "Hi" }],
							api: "anthropic-messages",
							provider: "anthropic",
							model: "claude-sonnet-4-5",
							usage: {
								input: 10,
								output: 1,
								cacheRead: 3,
								cacheWrite: 0,
								totalTokens: 14,
								cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
							},
							stopReason: "stop",
							timestamp: 1700000000001,
						},
						{ role: "user", content: "Again", timestamp: 1700000000002 },
					],
				},
			],
			options: { apiKey: "test-key", sessionId: "sess-thread" },
		});

		// A request whose strict tools exceed Claude's limits is rebuilt once without `strict`, and
		// the session is remembered so a later request starts downgraded.
		scenarios.strict_fallback = await runPasses({
			passes: [
				[
					{
						status: 400,
						statusText: "Bad Request",
						raw: [
							JSON.stringify({
								type: "invalid_request_error",
								error: {
									type: "invalid_request_error",
									message: "Too many strict tools (40) were requested",
								},
							}),
						],
					},
					{
						raw: [
							frame(messageStart()),
							frame({ type: "content_block_start", index: 0, content_block: { type: "text", text: "" } }),
							frame({ type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "ok" } }),
							frame({ type: "content_block_stop", index: 0 }),
							frame({ type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 1 } }),
							frame({ type: "message_stop" }),
						],
					},
				],
			],
			contexts: [
				{
					systemPrompt: "tools",
					messages: [{ role: "user", content: "list", timestamp: 1700000000000 }],
					tools: [
						{
							name: "read",
							description: "Read a file",
							constrainedSampling: { type: "json_schema", strict: "prefer" },
							parameters: {
								type: "object",
								properties: { path: { type: "string" } },
								required: ["path"],
								additionalProperties: false,
							},
						},
					],
				},
			],
			options: { apiKey: "test-key", sessionId: "sess-strict" },
			model_: {
				...model,
				compat: { supportsStrictTools: true, supportsMessageThreads: false },
			},
		});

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
