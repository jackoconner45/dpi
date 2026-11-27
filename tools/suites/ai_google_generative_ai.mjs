// Golden values for the Gemini adapter (api/google-generative-ai.ts) over api/google-shared.ts.
//
// Gemini is the first half of the Google family. The request is assembled by `@google/genai` from the
// adapter's `params` object: every `Content`, every `Part` and the `generationConfig` are copied
// through generated converters that write their members in a fixed order, and that order is what a
// recorded body shows. So the suite records:
//
//   1. The request: the full URL including `?alt=sse`, the header list in order, and the body text.
//   2. Every event and the terminal message, including `usageMetadata` mapping and the priced cost.
//   3. The failures: a non-2xx with a plain and with a JSON body, an in-band error chunk, a blocked
//      prompt, an unhandled finish reason, a stream that ends without one, a trailing partial
//      segment, and a `data:` line that is not JSON.
//
// The transport is a scripted `fetch` and the clock is pinned, as in the other suites.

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
	const { stream, streamSimple } = await import(`${SOURCE}/api/google-generative-ai.ts`);
	const { normalizeContext } = await import(`${SOURCE}/utils/transcript.ts`);

	const realNow = Date.now;
	const realPerformanceNow = performance.now;
	Date.now = () => FIXED_NOW;
	// `durationMs` is measured with the monotonic clock from the stream's creation, so it must be
	// pinned too or every fixture records how long the run took.
	Object.defineProperty(performance, "now", { value: () => 0, configurable: true, writable: true });

	try {
		const model = {
			id: "gemini-2.5-flash",
			name: "Gemini 2.5 Flash",
			api: "google-generative-ai",
			provider: "google",
			baseUrl: "https://generativelanguage.googleapis.com",
			reasoning: true,
			input: ["text", "image"],
			cost: { input: 0.3, output: 2.5, cacheRead: 0.075, cacheWrite: 0 },
			contextWindow: 1048576,
			maxTokens: 65536,
		};

		const baseContext = {
			messages: [{ role: "user", content: "Hello", timestamp: 1700000000000 }],
		};

		const respond = (chunks, { status = 200, statusText = "OK", headers = {} } = {}) => {
			const calls = [];
			const encoder = new TextEncoder();
			const encoded = chunks.map((chunk) => (typeof chunk === "string" ? encoder.encode(chunk) : chunk));
			const responseChunks = encoded.map((chunk) => Buffer.from(chunk).toString("base64"));
			const decode = () =>
				new TextDecoder().decode(Buffer.concat(encoded.map((chunk) => Buffer.from(chunk))));
			const fetch = async (url, init) => {
				// The SDK passes a plain record, so its entries keep the insertion order it wrote.
				const headerEntries =
					init.headers instanceof Headers
						? [...init.headers.entries()]
						: Object.entries(init.headers ?? {});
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
					text: async () => decode(),
					json: async () => JSON.parse(decode()),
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

		const run = async ({
			events,
			raw,
			options = {},
			context = baseContext,
			response,
			simple = false,
			model_ = model,
		}) => {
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
				// The response the scripted transport produced, so a replay sends the same status and
				// the same headers: a JSON content type changes how the SDK builds its error message.
				responseStatus: scripted.status ?? 200,
				responseStatusText: scripted.statusText ?? "OK",
				responseHeaders: JSON.parse(JSON.stringify(scripted.headers ?? {})),
				options: optionsForRecord,
				context: JSON.parse(JSON.stringify(context)),
				simple,
				modelOverride: modelOverride === null ? null : JSON.parse(JSON.stringify(modelOverride)),
				events: stripStacks(observed),
				eventTypes: observed.map((event) => event.type),
				result: stripStacks(JSON.parse(JSON.stringify(result))),
			};
		};

		const scenarios = {};

		// The smallest request that streams: one text delta, one finish, one usage block.
		scenarios.text_only = await run({
			events: [
				{
					candidates: [{ content: { parts: [{ text: "Hel" }, { text: "lo" }], role: "model" } }],
				},
				{
					candidates: [{ content: { parts: [{ text: "" }], role: "model" }, finishReason: "STOP" }],
					usageMetadata: {
						promptTokenCount: 10,
						candidatesTokenCount: 2,
						totalTokenCount: 12,
					},
					responseId: "resp-1",
				},
			],
			options: { apiKey: "test-key" },
		});

		// `thought: true` opens a thinking block; the signature rides on the first delta only and must
		// survive the later deltas that carry none.
		scenarios.thinking_then_text = await run({
			events: [
				{
					candidates: [
						{
							content: {
								parts: [{ text: "Let me ", thought: true, thoughtSignature: "c2lnbmF0dXJl" }],
								role: "model",
							},
						},
					],
				},
				{
					candidates: [
						{ content: { parts: [{ text: "think.", thought: true }], role: "model" } },
					],
				},
				{
					candidates: [
						{ content: { parts: [{ text: "Answer" }], role: "model" }, finishReason: "STOP" },
					],
					usageMetadata: {
						promptTokenCount: 10,
						candidatesTokenCount: 2,
						thoughtsTokenCount: 40,
						cachedContentTokenCount: 4,
						totalTokenCount: 52,
					},
				},
			],
			options: { apiKey: "test-key" },
		});

		// A function call with an id the provider chose: the id must survive untouched.
		scenarios.tool_call_with_id = await run({
			events: [
				{
					candidates: [
						{
							content: {
								parts: [
									{ text: "Reading." },
									{
										functionCall: { id: "call_provided", name: "read", args: { path: "a.txt" } },
										thoughtSignature: "c2ln",
									},
								],
								role: "model",
							},
						},
					],
				},
				{
					candidates: [{ finishReason: "STOP" }],
					usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5, totalTokenCount: 15 },
				},
			],
			options: { apiKey: "test-key" },
		});

		// A call without an id gets `<name>_<now>_<counter>`, and the counter is process-global.
		scenarios.tool_call_without_id = await run({
			events: [
				{
					candidates: [
						{
							content: {
								parts: [{ functionCall: { name: "read", args: { path: "a.txt" } } }],
								role: "model",
							},
						},
					],
				},
				{ candidates: [{ finishReason: "STOP" }] },
			],
			options: { apiKey: "test-key" },
		});

		// Two calls in one response sharing an id: only the first keeps it.
		scenarios.duplicate_tool_call_id = await run({
			events: [
				{
					candidates: [
						{
							content: {
								parts: [
									{ functionCall: { id: "call_same", name: "read", args: { path: "a" } } },
									{ functionCall: { id: "call_same", name: "grep", args: { pattern: "b" } } },
								],
								role: "model",
							},
						},
					],
				},
				{ candidates: [{ finishReason: "STOP" }] },
			],
			options: { apiKey: "test-key" },
		});

		// The whole request surface for a budget model: temperature, max output, a forced tool choice,
		// a thinking budget, and a caller header that must survive alongside the SDK's own.
		scenarios.full_options = await run({
			events: [{ candidates: [{ finishReason: "STOP" }] }],
			options: {
				apiKey: "test-key",
				temperature: 0.5,
				maxTokens: 100,
				toolChoice: "any",
				thinking: { enabled: true, budgetTokens: 2048 },
				headers: { "x-custom": "1" },
			},
		});

		// A model that takes a discrete level instead of a budget.
		scenarios.thinking_level_model = await run({
			events: [{ candidates: [{ finishReason: "STOP" }] }],
			options: { apiKey: "test-key", thinking: { enabled: true, level: "HIGH" } },
			model_: { ...model, id: "gemini-3-pro-preview" },
		});

		// Thinking explicitly off: a budget model is told `0`.
		scenarios.thinking_disabled = await run({
			events: [{ candidates: [{ finishReason: "STOP" }] }],
			options: { apiKey: "test-key", thinking: { enabled: false } },
		});

		// A reasoning model with no `thinking` member at all sends nothing.
		scenarios.thinking_absent = await run({
			events: [{ candidates: [{ finishReason: "STOP" }] }],
			options: { apiKey: "test-key" },
		});

		// `streamSimple` on a budget model derives the budget from the level.
		scenarios.stream_simple_budget = await run({
			events: [{ candidates: [{ finishReason: "STOP" }] }],
			options: { apiKey: "test-key", reasoning: "medium" },
			simple: true,
		});

		// `streamSimple` on a level model sends the level, not a budget.
		scenarios.stream_simple_level = await run({
			events: [{ candidates: [{ finishReason: "STOP" }] }],
			options: { apiKey: "test-key", reasoning: "high" },
			simple: true,
			model_: { ...model, id: "gemini-3-pro-preview" },
		});

		// No reasoning requested: thinking is explicitly disabled, not omitted.
		scenarios.stream_simple_no_reasoning = await run({
			events: [{ candidates: [{ finishReason: "STOP" }] }],
			options: { apiKey: "test-key" },
			simple: true,
		});

		// Tool declarations: a strict-mode model rewrites schemas, and `toolChoice: "auto"` plus a
		// strict tool selects `VALIDATED`.
		scenarios.tool_declarations = await run({
			events: [{ candidates: [{ finishReason: "STOP" }] }],
			options: { apiKey: "test-key", toolChoice: "auto" },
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
									properties: { path: { type: "string", const: "fixed" }, limit: { type: "number" } },
									required: ["path"],
									$schema: "https://json-schema.org/draft/2020-12/schema",
								},
								constrainedSampling: { type: "json_schema", strict: "require" },
							},
							{
								name: "grep",
								description: "Search",
								parameters: { type: "object", properties: {}, additionalProperties: false },
							},
						],
						timestamp: 0,
					},
					{ role: "user", content: "Hello", timestamp: 1700000000000 },
				],
			},
			model_: { ...model, id: "gemini-3-pro-preview" },
		});

		// Without strict tools, an explicit `auto` maps to `AUTO`.
		scenarios.tool_choice_auto_unstrict = await run({
			events: [{ candidates: [{ finishReason: "STOP" }] }],
			options: { apiKey: "test-key", toolChoice: "auto" },
			context: {
				messages: [
					{
						role: "system",
						content: "You are pi.",
						toolsAdded: [
							{
								name: "read",
								description: "Read a file",
								parameters: { type: "object", properties: { path: { type: "string" } } },
							},
						],
						timestamp: 0,
					},
					{ role: "user", content: "Hello", timestamp: 1700000000000 },
				],
			},
		});

		// A transcript exercising every part kind: an assistant thinking block, text with a signature,
		// a tool call with a signature, and the matching result.
		scenarios.transcript_parts = await run({
			events: [{ candidates: [{ finishReason: "STOP" }] }],
			options: { apiKey: "test-key" },
			context: {
				messages: [
					{ role: "system", content: "You are pi.", timestamp: 0 },
					{ role: "user", content: "go", timestamp: 1700000000000 },
					{
						role: "assistant",
						content: [
							{ type: "thinking", thinking: "Plan.", thinkingSignature: "dGhpbms=" },
							{ type: "text", text: "Reading.", textSignature: "dGV4dA==" },
							{
								type: "toolCall",
								id: "call_1",
								name: "read",
								arguments: { path: "a.txt" },
								thoughtSignature: "dGNhbGw=",
							},
						],
						api: "google-generative-ai",
						provider: "google",
						model: "gemini-2.5-flash",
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
						toolCallId: "call_1",
						toolName: "read",
						content: [{ type: "text", text: "contents" }],
						isError: false,
						timestamp: 1700000000002,
					},
				],
			},
		});

		// Two results in a row must share one user turn, as Cloud Code Assist requires.
		scenarios.merged_tool_results = await run({
			events: [{ candidates: [{ finishReason: "STOP" }] }],
			options: { apiKey: "test-key" },
			context: {
				messages: [
					{ role: "user", content: "go", timestamp: 1700000000000 },
					{
						role: "assistant",
						content: [
							{ type: "toolCall", id: "call_a", name: "read", arguments: { path: "a" } },
							{ type: "toolCall", id: "call_b", name: "read", arguments: { path: "b" } },
						],
						api: "google-generative-ai",
						provider: "google",
						model: "gemini-3-pro-preview",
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
						toolCallId: "call_a",
						toolName: "read",
						content: [{ type: "text", text: "A" }],
						isError: false,
						timestamp: 1700000000002,
					},
					{
						role: "toolResult",
						toolCallId: "call_b",
						toolName: "read",
						content: [{ type: "text", text: "B" }],
						isError: true,
						timestamp: 1700000000003,
					},
				],
			},
			model_: { ...model, id: "gemini-3-pro-preview" },
		});

		// A model below Gemini 3 has no explicit call ids and gets the image in a separate turn.
		scenarios.tool_result_image_legacy = await run({
			events: [{ candidates: [{ finishReason: "STOP" }] }],
			options: { apiKey: "test-key" },
			context: {
				messages: [
					{ role: "user", content: "go", timestamp: 1700000000000 },
					{
						role: "assistant",
						content: [{ type: "toolCall", id: "call_1", name: "read", arguments: { path: "a" } }],
						api: "google-generative-ai",
						provider: "google",
						model: "gemini-2.5-flash",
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
						toolCallId: "call_1",
						toolName: "read",
						content: [
							{ type: "text", text: "see this" },
							{ type: "image", mimeType: "image/png", data: "aGVsbG8=" },
						],
						isError: false,
						timestamp: 1700000000002,
					},
				],
			},
		});

		// The same result on Gemini 3 nests the image inside the response.
		scenarios.tool_result_image_multimodal = await run({
			events: [{ candidates: [{ finishReason: "STOP" }] }],
			options: { apiKey: "test-key" },
			context: {
				messages: [
					{ role: "user", content: "go", timestamp: 1700000000000 },
					{
						role: "assistant",
						content: [{ type: "toolCall", id: "call_1", name: "read", arguments: { path: "a" } }],
						api: "google-generative-ai",
						provider: "google",
						model: "gemini-3-pro-preview",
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
						toolCallId: "call_1",
						toolName: "read",
						content: [
							{ type: "text", text: "see this" },
							{ type: "image", mimeType: "image/png", data: "aGVsbG8=" },
						],
						isError: false,
						timestamp: 1700000000002,
					},
				],
			},
			model_: { ...model, id: "gemini-3-pro-preview" },
		});

		// An unanswered tool call gets a synthetic result before the request is built.
		scenarios.orphaned_tool_call = await run({
			events: [{ candidates: [{ finishReason: "STOP" }] }],
			options: { apiKey: "test-key" },
			context: {
				messages: [
					{ role: "user", content: "go", timestamp: 1700000000000 },
					{
						role: "assistant",
						content: [{ type: "toolCall", id: "call_1", name: "read", arguments: { path: "a" } }],
						api: "google-generative-ai",
						provider: "google",
						model: "gemini-2.5-flash",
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

		// A user turn with an image, on a model that takes images.
		scenarios.user_image = await run({
			events: [{ candidates: [{ finishReason: "STOP" }] }],
			options: { apiKey: "test-key" },
			context: {
				messages: [
					{
						role: "user",
						content: [
							{ type: "text", text: "what is this" },
							{ type: "image", mimeType: "image/png", data: "aGVsbG8=" },
						],
						timestamp: 1700000000000,
					},
				],
			},
		});

		// A user image on a model that takes none: the transcript conversion replaces it.
		scenarios.image_not_supported = await run({
			events: [{ candidates: [{ finishReason: "STOP" }] }],
			options: { apiKey: "test-key" },
			context: {
				messages: [
					{
						role: "user",
						content: [
							{ type: "text", text: "what is this" },
							{ type: "image", mimeType: "image/png", data: "aGVsbG8=" },
						],
						timestamp: 1700000000000,
					},
				],
			},
			model_: { ...model, input: ["text"] },
		});

		// A model with no base URL: the SDK falls back to its own endpoint and default version.
		scenarios.default_base_url = await run({
			events: [{ candidates: [{ finishReason: "STOP" }] }],
			options: { apiKey: "test-key" },
			model_: { ...model, baseUrl: "" },
		});

		// A prompt Google refused before generating: the block message wins over the missing finish.
		scenarios.prompt_blocked = await run({
			events: [
				{
					promptFeedback: {
						blockReason: "SAFETY",
						blockReasonMessage: "nope",
						safetyRatings: [
							{ category: "HARM_CATEGORY_HATE_SPEECH", probability: "HIGH" },
							{ category: "HARM_CATEGORY_DANGEROUS_CONTENT" },
						],
					},
				},
			],
			options: { apiKey: "test-key" },
		});

		// A safety finish: the turn ends as an error carrying the raw reason.
		scenarios.safety_finish = await run({
			events: [
				{
					candidates: [
						{
							content: { parts: [{ text: "partial" }], role: "model" },
							finishReason: "SAFETY",
						},
					],
				},
			],
			options: { apiKey: "test-key" },
		});

		// A finish reason the adapter does not know throws.
		scenarios.unknown_finish_reason = await run({
			events: [{ candidates: [{ content: { parts: [] }, finishReason: "WEIRD" }] }],
			options: { apiKey: "test-key" },
		});

		// Chunks but no finish reason: the stream is incomplete.
		scenarios.no_finish_reason = await run({
			events: [{ candidates: [{ content: { parts: [{ text: "hi" }] } }] }],
			options: { apiKey: "test-key" },
		});

		// A body with no events at all.
		scenarios.empty_body = await run({ raw: [], options: { apiKey: "test-key" } });

		// An in-band error chunk.
		scenarios.in_stream_error = await run({
			raw: [
				`data: ${JSON.stringify({ error: { code: 503, message: "overloaded", status: "UNAVAILABLE" } })}\n\n`,
			],
			options: { apiKey: "test-key" },
		});

		// A non-2xx response with a JSON body.
		scenarios.http_error_json = await run({
			response: {
				status: 503,
				statusText: "Service Unavailable",
				raw: [JSON.stringify({ error: { code: 503, message: "overloaded", status: "UNAVAILABLE" } })],
			},
			options: { apiKey: "test-key" },
		});

		// A non-2xx response the server labelled as JSON: the SDK parses the body and re-serialises it.
		scenarios.http_error_json_content_type = await run({
			response: {
				status: 429,
				statusText: "Too Many Requests",
				headers: { "content-type": "application/json; charset=UTF-8" },
				raw: [JSON.stringify({ error: { code: 429, message: "slow down", status: "RESOURCE_EXHAUSTED" } })],
			},
			options: { apiKey: "test-key" },
		});

		// A non-2xx response with no body.
		scenarios.http_error_empty = await run({
			response: { status: 503, statusText: "", raw: [] },
			options: { apiKey: "test-key" },
		});

		// Lines that are not `data:` are ignored, and an event may precede the data line.
		scenarios.non_data_lines = await run({
			raw: [
				`event: ping\n\n`,
				`: comment\n\n`,
				`data: ${JSON.stringify({ candidates: [{ finishReason: "STOP" }] })}\r\n\r\n`,
			],
			options: { apiKey: "test-key" },
		});

		// A body split at arbitrary offsets, including inside a multi-byte character.
		scenarios.chunked_body = await run({
			response: {
				raw: (() => {
					const text =
						`data: ${JSON.stringify({ candidates: [{ content: { parts: [{ text: "héllo" }] } }] })}\r\n\r\n` +
						`data: ${JSON.stringify({ candidates: [{ finishReason: "STOP" }] })}\r\n\r\n`;
					const bytes = new TextEncoder().encode(text);
					const chunks = [];
					for (let index = 0; index < bytes.length; index += 7) {
						chunks.push(bytes.slice(index, index + 7));
					}
					return chunks;
				})(),
			},
			options: { apiKey: "test-key" },
		});

		// A trailing segment with no delimiter is the SDK's "Incomplete JSON segment".
		scenarios.incomplete_tail = await run({
			raw: [`data: ${JSON.stringify({ candidates: [{ finishReason: "STOP" }] })}`],
			options: { apiKey: "test-key" },
		});

		// An empty `data:` payload is a JSON parse failure, not a skipped event.
		scenarios.empty_data_line = await run({
			raw: ["data: \r\n\r\n"],
			options: { apiKey: "test-key" },
		});

		// A `data:` payload that is not JSON.
		scenarios.not_json = await run({
			raw: ["data: {oops}\r\n\r\n"],
			options: { apiKey: "test-key" },
		});

		// No API key: no request is issued at all.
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
