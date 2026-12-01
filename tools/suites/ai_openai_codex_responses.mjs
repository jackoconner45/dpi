// Golden values for the OpenAI Codex Responses adapter (api/openai-codex-responses.ts).
//
// The Codex adapter speaks the Responses wire shape but does *not* go through the `openai` SDK: it
// resolves its own URL (`<base>/codex/responses`), builds a `Headers` itself, takes the account id
// out of the ChatGPT JWT, and calls `fetch` directly. So what is recorded here is the adapter's own
// request, not an SDK envelope: no `x-stainless-*`, no `accept: application/json` default, and a
// header list that is sorted only because a `Headers` yields its entries sorted.
//
// Two details of this adapter's wire are recorded separately because they are not the JSON body:
//
//   * **The SSE body is zstd-compressed**, because `node:zlib` offers it here exactly as it does in
//     production. The uncompressed JSON is still the contract, so each request records the
//     decompressed text (`bodyDecompressedText`) next to the bytes it sent (`bodyZstdBase64`): the
//     compressed frame is not compared, because two zstd implementations need not agree on it.
//     `zstd_unavailable_fallback` is the one case that runs with the compressor removed, which is the
//     branch a browser/Vite build takes; the port cannot take it (it always has a compressor), and
//     the Rust oracle names it.
//   * **`transport: "sse"` everywhere except the fallback scenario.** With `auto` the adapter would
//     try a real WebSocket to chatgpt.com; `websocket_fallback` runs with no `WebSocket` global, which
//     is the branch that records a `provider_transport_failure` diagnostic and then uses SSE.
//
// Every scenario records all its requests (`requests`, never a single aliased `request`), the delays
// the retry policy asked for, every event copied at push time, and the terminal message.

import { registerHooks } from "node:module";
import zlib from "node:zlib";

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

/// A ChatGPT access token: three dot-separated parts, the payload carrying the account id claim.
function accessToken(accountId) {
	const encode = (value) => Buffer.from(JSON.stringify(value)).toString("base64");
	const payload = { "https://api.openai.com/auth": { chatgpt_account_id: accountId } };
	return `${encode({ alg: "none", typ: "JWT" })}.${encode(payload)}.signature`;
}

/// Runs `body` with zstd request compression unavailable, which is the original's browser branch.
async function withoutZstd(body) {
	const real = zlib.zstdCompressSync;
	zlib.zstdCompressSync = undefined;
	try {
		return await body();
	} finally {
		zlib.zstdCompressSync = real;
	}
}

export async function generate() {
	const { stream, streamSimple } = await import(`${SOURCE}/api/openai-codex-responses.ts`);
	const { normalizeContext } = await import(`${SOURCE}/utils/transcript.ts`);

	const realNow = Date.now;
	const realPerformanceNow = performance.now;
	const realSetTimeout = globalThis.setTimeout;
	Date.now = () => FIXED_NOW;
	Object.defineProperty(performance, "now", { value: () => 0, configurable: true, writable: true });

	try {
		const token = accessToken("acct_123");
		const model = {
			id: "gpt-5.1-codex",
			name: "GPT-5.1 Codex",
			api: "openai-codex-responses",
			provider: "openai-codex",
			baseUrl: "https://chatgpt.com/backend-api",
			reasoning: false,
			input: ["text", "image"],
			cost: { input: 1, output: 2, cacheRead: 0.1, cacheWrite: 0 },
			contextWindow: 400000,
			maxTokens: 128000,
		};

		const baseContext = {
			messages: [{ role: "user", content: "Hello", timestamp: 1700000000000 }],
		};

		// `responses` scripts one reply per fetch call, so a retry scenario answers more than once.
		const respond = (responses) => {
			const calls = [];
			const encoder = new TextEncoder();
			const encoded = responses.map((response) => {
				const chunks = (response.chunks ?? []).map((chunk) =>
					typeof chunk === "string" ? encoder.encode(chunk) : chunk,
				);
				return {
					...response,
					chunks,
					responseChunks: chunks.map((chunk) => Buffer.from(chunk).toString("base64")),
				};
			});
			let call = 0;
			const fetch = async (url, init) => {
				const headerEntries =
					init.headers instanceof Headers
						? [...init.headers.entries()]
						: Object.entries(init.headers ?? {});
				const scripted = encoded[Math.min(call, encoded.length - 1)];
				call += 1;
				const compressed = init.body instanceof Uint8Array;
				// What this attempt answers: a retry scenario scripts one response per attempt, so each
				// recorded request carries the status and body the original received for it.
				const status = scripted.status ?? 200;
				calls.push({
					url: String(url),
					method: init.method,
					headers: Object.fromEntries(headerEntries),
					headerNames: headerEntries.map(([name]) => name),
					bodyText: typeof init.body === "string" ? init.body : null,
					...(compressed
						? {
								bodyZstdBase64: Buffer.from(init.body).toString("base64"),
								bodyDecompressedText: zlib.zstdDecompressSync(init.body).toString("utf8"),
							}
						: {}),
					responseStatus: status,
					responseHeaders: Object.fromEntries(new Headers(scripted.headers ?? {}).entries()),
					responseStatusText: scripted.statusText ?? "OK",
					responseBodyless: scripted.bodyless === true,
					responseChunks: scripted.responseChunks,
				});
				let index = 0;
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
			responses,
			onResponse,
		}) => {
			const modelOverride = model_ === model ? null : model_;
			const chunks =
				raw !== undefined
					? raw
					: events !== undefined
						? events.map((event) => `data: ${JSON.stringify(event)}\n\n`)
						: (responses?.[0].chunks ?? []);
			const scripted =
				responses !== undefined
					? responses.map((response, index) =>
							index === 0 ? { ...response, chunks } : response,
						)
					: [{ chunks }];
			const { fetch, calls, encoded } = respond(scripted);
			const optionsForRecord = JSON.parse(JSON.stringify(options ?? {}));
			const observedResponses = [];
			const delays = [];
			globalThis.setTimeout = (fn, ms, ...args) => {
				delays.push(ms);
				return realSetTimeout(fn, ms, ...args);
			};
			try {
				const eventStream = (simple ? streamSimple : stream)(
					model_,
					normalizeContext(context),
					{
						...options,
						fetch,
						...(onResponse
							? { onResponse: (r) => observedResponses.push(JSON.parse(JSON.stringify(r))) }
							: {}),
					},
				);
				const observed = [];
				for await (const event of eventStream) observed.push(JSON.parse(JSON.stringify(event)));
				const result = await eventStream.result();
				return {
					requests: calls,
					responseChunks: encoded[0]?.responseChunks ?? [],
					options: optionsForRecord,
					context: JSON.parse(JSON.stringify(context)),
					simple,
					modelOverride: modelOverride === null ? null : JSON.parse(JSON.stringify(modelOverride)),
					responses: observedResponses,
					delays,
					events: stripStacks(observed),
					eventTypes: observed.map((event) => event.type),
					result: stripStacks(JSON.parse(JSON.stringify(result))),
				};
			} finally {
				globalThis.setTimeout = realSetTimeout;
			}
		};

		// Everything but the fallback scenario asks for SSE: with `auto` the adapter would open a real
		// WebSocket to chatgpt.com.
		const sse = { transport: "sse" };

		// A reasoning summary, a text answer, and a function call whose arguments arrive in two deltas,
		// closed by `response.completed`, which also carries the usage.
		const textAndToolCall = [
			{
				type: "response.created",
				response: { id: "resp_1", status: "in_progress", output: [] },
			},
			{
				type: "response.output_item.added",
				output_index: 0,
				item: { type: "reasoning", id: "rs_1", summary: [] },
			},
			{ type: "response.reasoning_summary_text.delta", output_index: 0, item_id: "rs_1", delta: "Let me " },
			{ type: "response.reasoning_summary_text.delta", output_index: 0, item_id: "rs_1", delta: "think." },
			{
				type: "response.output_item.done",
				output_index: 0,
				item: {
					type: "reasoning",
					id: "rs_1",
					summary: [{ type: "summary_text", text: "Let me think." }],
					encrypted_content: "enc_1",
				},
			},
			{
				type: "response.output_item.added",
				output_index: 1,
				item: { type: "message", id: "msg_1", role: "assistant", content: [], status: "in_progress" },
			},
			{ type: "response.output_text.delta", output_index: 1, item_id: "msg_1", delta: "Hel" },
			{ type: "response.output_text.delta", output_index: 1, item_id: "msg_1", delta: "lo" },
			{
				type: "response.output_item.done",
				output_index: 1,
				item: {
					type: "message",
					id: "msg_1",
					role: "assistant",
					status: "completed",
					content: [{ type: "output_text", text: "Hello", annotations: [] }],
				},
			},
			{
				type: "response.output_item.added",
				output_index: 2,
				item: { type: "function_call", id: "fc_1", call_id: "call_1", name: "read", arguments: "" },
			},
			{ type: "response.function_call_arguments.delta", output_index: 2, item_id: "fc_1", delta: '{"pa' },
			{ type: "response.function_call_arguments.delta", output_index: 2, item_id: "fc_1", delta: 'th":"a.txt"}' },
			{
				type: "response.output_item.done",
				output_index: 2,
				item: {
					type: "function_call",
					id: "fc_1",
					call_id: "call_1",
					name: "read",
					arguments: '{"path":"a.txt"}',
					status: "completed",
				},
			},
			{
				type: "response.completed",
				response: {
					id: "resp_1",
					status: "completed",
					end_turn: true,
					output: [],
					usage: {
						input_tokens: 12,
						output_tokens: 7,
						total_tokens: 19,
						input_tokens_details: { cached_tokens: 0, cache_write_tokens: 0 },
						output_tokens_details: { reasoning_tokens: 3 },
					},
				},
			},
		];

		const scenarios = {};

		{
			scenarios.text_and_tool_call = await run({
				events: textAndToolCall,
				options: { apiKey: token, maxTokens: 100, temperature: 0.5, ...sse },
			});

			scenarios.observed_response = await run({
				events: textAndToolCall,
				options: { apiKey: token, ...sse },
				onResponse: true,
			});

			// `response.reasoning_text.delta` fills the reasoning item, and a summary part boundary adds
			// the blank line between parts.
			scenarios.reasoning_text = await run({
				events: [
					{ type: "response.created", response: { id: "resp_r", status: "in_progress" } },
					{
						type: "response.output_item.added",
						output_index: 0,
						item: { type: "reasoning", id: "rs_r", summary: [] },
					},
					{ type: "response.reasoning_summary_text.delta", output_index: 0, delta: "part one" },
					{ type: "response.reasoning_summary_part.done", output_index: 0 },
					{ type: "response.reasoning_summary_text.delta", output_index: 0, delta: "part two" },
					{ type: "response.reasoning_text.delta", output_index: 0, delta: " raw" },
					{
						type: "response.output_item.done",
						output_index: 0,
						item: {
							type: "reasoning",
							id: "rs_r",
							summary: [{ type: "summary_text", text: "part one\n\npart two" }],
							content: [{ type: "reasoning_text", text: "part one\n\npart two raw" }],
						},
					},
					{ type: "response.completed", response: { id: "resp_r", status: "completed" } },
				],
				options: { apiKey: token, ...sse },
				model_: { ...model, reasoning: true },
			});

			// A refusal delta lands in the text block, and `output_item.done` writes the refusal content.
			scenarios.refusal = await run({
				events: [
					{ type: "response.created", response: { id: "resp_f", status: "in_progress" } },
					{
						type: "response.output_item.added",
						output_index: 0,
						item: { type: "message", id: "msg_f", role: "assistant", content: [] },
					},
					{ type: "response.refusal.delta", output_index: 0, delta: "I cannot " },
					{ type: "response.refusal.delta", output_index: 0, delta: "do that." },
					{
						type: "response.output_item.done",
						output_index: 0,
						item: {
							type: "message",
							id: "msg_f",
							role: "assistant",
							status: "completed",
							content: [{ type: "refusal", refusal: "I cannot do that." }],
						},
					},
					{ type: "response.completed", response: { id: "resp_f", status: "completed" } },
				],
				options: { apiKey: token, ...sse },
			});

			// A custom (grammar) tool call: its input arrives as deltas and is decoded into the one
			// property the declaration named.
			scenarios.grammar_tool = await run({
				events: [
					{ type: "response.created", response: { id: "resp_g", status: "in_progress" } },
					{
						type: "response.output_item.added",
						output_index: 0,
						item: { type: "custom_tool_call", id: "ctc_1", call_id: "call_g", name: "shell", input: "" },
					},
					{ type: "response.custom_tool_call_input.delta", output_index: 0, delta: "ls" },
					{ type: "response.custom_tool_call_input.delta", output_index: 0, delta: " -l" },
					{
						type: "response.output_item.done",
						output_index: 0,
						item: {
							type: "custom_tool_call",
							id: "ctc_1",
							call_id: "call_g",
							name: "shell",
							input: "ls -l",
							status: "completed",
						},
					},
					{
						type: "response.completed",
						response: { id: "resp_g", status: "completed", usage: { input_tokens: 3, output_tokens: 2, total_tokens: 5 } },
					},
				],
				options: { apiKey: token, ...sse },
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
				model_: { ...model, compat: { supportsOpenAIGrammarTools: true } },
			});

			// The full request: a session id (two affinity headers), a text verbosity, a preset tool
			// choice, an effort with a summary, a model mapping for the effort, a service tier,
			// sampling parameters appended last, and a caller header.
			scenarios.full_options = await run({
				events: [
					{ type: "response.created", response: { id: "resp_full", status: "in_progress" } },
					{
						type: "response.output_item.added",
						output_index: 0,
						item: { type: "function_call", id: "fc_9", call_id: "call_9", name: "read", arguments: "" },
					},
					{
						type: "response.output_item.done",
						output_index: 0,
						item: {
							type: "function_call",
							id: "fc_9",
							call_id: "call_9",
							name: "read",
							arguments: '{"path":"a"}',
							status: "completed",
						},
					},
					{ type: "response.completed", response: { id: "resp_full", status: "completed" } },
				],
				options: {
					apiKey: token,
					sessionId: "sess-9",
					maxTokens: 2048,
					temperature: 0.2,
					toolChoice: "required",
					reasoningEffort: "high",
					reasoningSummary: "detailed",
					serviceTier: "flex",
					textVerbosity: "high",
					samplingParams: { top_p: 1, seed: 3 },
					headers: { "x-custom": "1" },
					...sse,
				},
				model_: {
					...model,
					reasoning: true,
					thinkingLevelMap: { high: "high-x", medium: "medium" },
					headers: { "x-model": "m" },
				},
			});

			// A short cap is raised to the API's 16-token floor.
			scenarios.min_output_tokens = await run({
				events: [{ type: "response.completed", response: { id: "resp_m", status: "completed" } }],
				options: { apiKey: token, maxTokens: 5, ...sse },
			});

			// A provider without the field omits it.
			scenarios.max_output_tokens_unsupported = await run({
				events: [{ type: "response.completed", response: { id: "resp_m2", status: "completed" } }],
				options: { apiKey: token, maxTokens: 4096, ...sse },
				model_: { ...model, compat: { supportsMaxOutputTokens: false } },
			});

			// Prompt caching: `none` sends no key and no affinity header; a long session id is cut to the
			// 64 code points OpenAI accepts.
			scenarios.cache_none = await run({
				events: [{ type: "response.completed", response: { id: "resp_c1", status: "completed" } }],
				options: { apiKey: token, cacheRetention: "none", sessionId: "sess-none", ...sse },
			});

			scenarios.cache_key_clamped = await run({
				events: [{ type: "response.completed", response: { id: "resp_c2", status: "completed" } }],
				options: { apiKey: token, sessionId: `${"s".repeat(70)}-tail`, ...sse },
			});

			// A reasoning model with no effort asks for the model's own `off` mapping, and omits the
			// effort entirely when that mapping is an explicit `null`.
			scenarios.reasoning_off_map = await run({
				events: [{ type: "response.completed", response: { id: "resp_off", status: "completed" } }],
				options: { apiKey: token, ...sse },
				model_: { ...model, reasoning: true, thinkingLevelMap: { off: "none" } },
			});

			scenarios.reasoning_off_null = await run({
				events: [{ type: "response.completed", response: { id: "resp_off2", status: "completed" } }],
				options: { apiKey: token, ...sse },
				model_: { ...model, reasoning: true, thinkingLevelMap: { off: null } },
			});

			// `service_tier: null` is a value the caller can send, so the body carries a null member.
			scenarios.service_tier_null = await run({
				events: [{ type: "response.completed", response: { id: "resp_null", status: "completed" } }],
				options: { apiKey: token, serviceTier: null, ...sse },
			});

			// `configuration_update` effort items: the first recorded level is the request's baseline and
			// is not emitted, so the body pins `reasoning.effort` to it and only later changes appear.
			scenarios.configuration_update = await run({
				events: [{ type: "response.created", response: { id: "resp_u", status: "in_progress" } }, { type: "response.completed", response: { id: "resp_u", status: "completed" } }],
				options: { apiKey: token, reasoningEffort: "low", ...sse },
				context: {
					messages: [
						{ role: "user", content: "first", timestamp: 1700000000001 },
						{
							role: "assistant",
							content: [{ type: "text", text: "one" }],
							api: "openai-codex-responses",
							provider: "openai-codex",
							model: "gpt-5.1-codex",
							providerThinkingLevel: "medium",
							usage: {
								input: 1,
								output: 1,
								cacheRead: 0,
								cacheWrite: 0,
								totalTokens: 2,
								cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
							},
							stopReason: "stop",
							timestamp: 1700000000002,
						},
						{ role: "user", content: "second", timestamp: 1700000000003 },
					],
				},
				model_: { ...model, reasoning: true, compat: { supportsMidConvoEffort: true } },
			});

			// An unchanged level emits nothing at all and pins the request effort to it.
			scenarios.configuration_update_unchanged = await run({
				events: [{ type: "response.completed", response: { id: "resp_u2", status: "completed" } }],
				options: { apiKey: token, reasoningEffort: "low", ...sse },
				context: {
					messages: [
						{ role: "user", content: "first", timestamp: 1700000000001 },
						{
							role: "assistant",
							content: [{ type: "text", text: "one" }],
							api: "openai-codex-responses",
							provider: "openai-codex",
							model: "gpt-5.1-codex",
							providerThinkingLevel: "low",
							usage: {
								input: 1,
								output: 1,
								cacheRead: 0,
								cacheWrite: 0,
								totalTokens: 2,
								cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
							},
							stopReason: "stop",
							timestamp: 1700000000002,
						},
					],
				},
				model_: { ...model, reasoning: true, compat: { supportsMidConvoEffort: true } },
			});

			// A transcript with an image, a replayed reasoning item, a text block and a tool call whose
			// id carries the Responses `|` separator, followed by its result.
			scenarios.rich_transcript = await run({
				events: [
					{ type: "response.created", response: { id: "resp_rich", status: "in_progress" } },
					{ type: "response.completed", response: { id: "resp_rich", status: "completed" } },
				],
				options: { apiKey: token, ...sse },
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
								{
									type: "thinking",
									thinking: "hmm",
									thinkingSignature:
										'{"type":"reasoning","id":"rs_9","summary":[{"type":"summary_text","text":"hmm"}],"encrypted_content":"enc_9"}',
								},
								{ type: "text", text: "Let me read.", textSignature: '{"v":1,"id":"msg_9","phase":"commentary"}' },
								{ type: "toolCall", id: "call_1|fc_1", name: "read", arguments: { path: "a.txt" } },
							],
							api: "openai-codex-responses",
							provider: "openai-codex",
							model: "gpt-5.1-codex",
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
							toolCallId: "call_1|fc_1",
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

			// A tool declaration set with strict mode, and a grammar tool that falls back because the
			// provider does not support them.
			scenarios.tool_declarations = await run({
				events: [
					{ type: "response.created", response: { id: "resp_t", status: "in_progress" } },
					{ type: "response.completed", response: { id: "resp_t", status: "completed" } },
				],
				options: { apiKey: token, ...sse },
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
						{
							name: "shell",
							description: "Run",
							parameters: { type: "object", properties: { cmd: { type: "string" } }, required: ["cmd"] },
							constrainedSampling: { type: "grammar", variants: { openai_lark: "start: /x/" } },
						},
					],
					messages: [{ role: "user", content: "Hello", timestamp: 1700000000000 }],
				},
				model_: { ...model, compat: { supportsStrictMode: true } },
			});

			// A mid-conversation system message that adds and removes tools, sent as `additional_tools`
			// items with a notice and a removal announcement.
			scenarios.additional_tools = await run({
				events: [{ type: "response.completed", response: { id: "resp_at", status: "completed" } }],
				options: { apiKey: token, ...sse },
				context: {
					messages: [
						{ role: "system", content: "base", timestamp: 1, toolsAdded: [
							{ name: "read", description: "Read", parameters: { type: "object", properties: { path: { type: "string" } }, required: ["path"] } },
						] },
						{ role: "user", content: "go", timestamp: 2 },
						{
							role: "system",
							content: "",
							timestamp: 3,
							toolsAdded: [
								{ name: "grep", description: "Search", parameters: { type: "object", properties: { q: { type: "string" } }, required: ["q"] } },
							],
							toolsRemoved: [{ name: "read" }],
						},
						{ role: "user", content: "next", timestamp: 4 },
					],
				},
				model_: { ...model, compat: { supportsMidConvoSystemMessages: true, supportsAdditionalTools: true } },
			});

			// The tool-search flavour: a client-executed search call and its output.
			scenarios.tool_search = await run({
				events: [{ type: "response.completed", response: { id: "resp_ts", status: "completed" } }],
				options: { apiKey: token, ...sse },
				context: {
					messages: [
						{ role: "system", content: "base", timestamp: 1 },
						{ role: "user", content: "go", timestamp: 2 },
						{
							role: "system",
							content: "",
							timestamp: 3,
							toolsAdded: [
								{ name: "grep", description: "Search", parameters: { type: "object", properties: { q: { type: "string" } }, required: ["q"] } },
							],
						},
					],
				},
				model_: { ...model, compat: { supportsMidConvoSystemMessages: true, supportsToolSearch: true } },
			});

			// A function call item naming a namespace, and an assistant message with nothing to send.
			scenarios.namespaced_call = await run({
				events: [
					{ type: "response.created", response: { id: "resp_ns", status: "in_progress" } },
					{
						type: "response.output_item.added",
						output_index: 0,
						item: { type: "function_call", id: "fc_ns", call_id: "call_ns", name: "ns.read", arguments: "", namespace: "fs" },
					},
					{
						type: "response.output_item.done",
						output_index: 0,
						item: {
							type: "function_call",
							id: "fc_ns",
							call_id: "call_ns",
							name: "ns.read",
							arguments: '{"path":"b"}',
							namespace: "fs",
							status: "completed",
						},
					},
					{ type: "response.completed", response: { id: "resp_ns", status: "completed" } },
				],
				options: { apiKey: token, ...sse },
			});

			scenarios.empty_assistant_dropped = await run({
				events: [{ type: "response.completed", response: { id: "resp_e2", status: "completed" } }],
				options: { apiKey: token, ...sse },
				context: {
					messages: [
						{ role: "user", content: "go", timestamp: 1 },
						{
							role: "assistant",
							content: [{ type: "text", text: "   " }],
							api: "openai-codex-responses",
							provider: "openai-codex",
							model: "gpt-5.1-codex",
							usage: {
								input: 0,
								output: 0,
								cacheRead: 0,
								cacheWrite: 0,
								totalTokens: 0,
								cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
							},
							stopReason: "stop",
							timestamp: 2,
						},
					],
				},
			});

			// The URL resolution: an empty base URL takes the Codex default, `<x>/codex` gains
			// `/responses`, and an already-complete path is kept after trailing slashes are stripped.
			scenarios.default_base_url = await run({
				events: [{ type: "response.completed", response: { id: "resp_d", status: "completed" } }],
				options: { apiKey: token, ...sse },
				model_: { ...model, baseUrl: "" },
			});

			scenarios.base_url_codex = await run({
				events: [{ type: "response.completed", response: { id: "resp_b1", status: "completed" } }],
				options: { apiKey: token, ...sse },
				model_: { ...model, baseUrl: "https://gateway.example/codex" },
			});

			scenarios.base_url_complete = await run({
				events: [{ type: "response.completed", response: { id: "resp_b2", status: "completed" } }],
				options: { apiKey: token, ...sse },
				model_: { ...model, baseUrl: "https://gateway.example/codex/responses///" },
			});

			// Stream failures.
			scenarios.incomplete_length = await run({
				events: [
					{ type: "response.created", response: { id: "resp_len", status: "in_progress" } },
					{
						type: "response.output_item.added",
						output_index: 0,
						item: { type: "message", id: "msg_len", role: "assistant", content: [] },
					},
					{ type: "response.output_text.delta", output_index: 0, delta: "trunc" },
					{
						type: "response.incomplete",
						response: {
							id: "resp_len",
							status: "incomplete",
							end_turn: false,
							incomplete_details: { reason: "max_output_tokens" },
							usage: { input_tokens: 5, output_tokens: 2, total_tokens: 7 },
						},
					},
				],
				options: { apiKey: token, ...sse },
			});

			scenarios.incomplete_content_filter = await run({
				events: [
					{ type: "response.created", response: { id: "resp_cf", status: "in_progress" } },
					{
						type: "response.incomplete",
						response: {
							id: "resp_cf",
							status: "incomplete",
							incomplete_details: { reason: "content_filter" },
						},
					},
				],
				options: { apiKey: token, ...sse },
			});

			// `response.done` is the Codex-specific terminal event: it is mapped onto
			// `response.completed`, and a status outside the accepted set is dropped.
			scenarios.response_done = await run({
				events: [
					{ type: "response.created", response: { id: "resp_done", status: "in_progress" } },
					{
						type: "response.output_item.added",
						output_index: 0,
						item: { type: "message", id: "msg_done", role: "assistant", content: [] },
					},
					{ type: "response.output_text.delta", output_index: 0, delta: "ok" },
					{ type: "response.done", response: { id: "resp_done", status: "completed", end_turn: true } },
				],
				options: { apiKey: token, ...sse },
			});

			scenarios.response_done_unknown_status = await run({
				events: [
					{ type: "response.created", response: { id: "resp_bogus", status: "in_progress" } },
					{ type: "response.done", response: { id: "resp_bogus", status: "bogus" } },
				],
				options: { apiKey: token, ...sse },
			});

			// A message item whose phase is `final_answer` also sets a stop reason, and the call turns it
			// into `toolUse` when the turn called a tool.
			scenarios.final_answer_phase = await run({
				events: [
					{ type: "response.created", response: { id: "resp_ph", status: "in_progress" } },
					{
						type: "response.output_item.added",
						output_index: 0,
						item: { type: "message", id: "msg_ph", role: "assistant", content: [] },
					},
					{ type: "response.output_text.delta", output_index: 0, delta: "answer" },
					{
						type: "response.output_item.done",
						output_index: 0,
						item: {
							type: "message",
							id: "msg_ph",
							role: "assistant",
							phase: "final_answer",
							status: "completed",
							content: [{ type: "output_text", text: "answer", annotations: [] }],
						},
					},
					{ type: "response.completed", response: { id: "resp_ph", status: "completed" } },
				],
				options: { apiKey: token, ...sse },
			});

			// Azure omits `encrypted_content` from `output_item.done` and sends it in
			// `response.completed.output`; the adapter backfills the signature.
			scenarios.encrypted_backfill = await run({
				events: [
					{ type: "response.created", response: { id: "resp_az", status: "in_progress" } },
					{
						type: "response.output_item.added",
						output_index: 0,
						item: { type: "reasoning", id: "rs_az", summary: [] },
					},
					{ type: "response.reasoning_summary_text.delta", output_index: 0, delta: "why" },
					{
						type: "response.output_item.done",
						output_index: 0,
						item: { type: "reasoning", id: "rs_az", summary: [{ type: "summary_text", text: "why" }] },
					},
					{
						type: "response.completed",
						response: {
							id: "resp_az",
							status: "completed",
							output: [
								{
									type: "reasoning",
									id: "rs_az",
									summary: [{ type: "summary_text", text: "why" }],
									encrypted_content: "enc_az",
								},
							],
						},
					},
				],
				options: { apiKey: token, ...sse },
				model_: { ...model, reasoning: true },
			});

			// Replayed reasoning the API withheld is recorded as a diagnostic; a `turn_boundary` removal
			// is not, because every earlier turn reports one.
			scenarios.reasoning_removals = await run({
				events: [
					{ type: "response.created", response: { id: "resp_rm", status: "in_progress" } },
					{
						type: "response.completed",
						response: {
							id: "resp_rm",
							status: "completed",
							input_transformations: [
								{ type: "reasoning", id: "rs_old", action: "removed", reason: "prefix_mismatch" },
								{ type: "reasoning", id: "rs_prev", action: "removed", reason: "turn_boundary" },
								{ type: "reasoning", id: "rs_keep", action: "kept", reason: "ok" },
							],
						},
					},
				],
				options: { apiKey: token, ...sse },
			});

			// Usage with a cache breakdown and a reasoning count, and the service tier's multiplier. The
			// response says `default`, so the request's `flex` tier is the one that prices it.
			scenarios.usage_and_tier = await run({
				events: [
					{ type: "response.created", response: { id: "resp_u3", status: "in_progress" } },
					{
						type: "response.completed",
						response: {
							id: "resp_u3",
							status: "completed",
							service_tier: "default",
							usage: {
								input_tokens: 100,
								output_tokens: 20,
								total_tokens: 120,
								input_tokens_details: { cached_tokens: 30, cache_write_tokens: 10 },
								output_tokens_details: { reasoning_tokens: 5 },
							},
						},
					},
				],
				options: { apiKey: token, serviceTier: "flex", ...sse },
				model_: { ...model, id: "gpt-5.5" },
			});

			scenarios.usage_priority_tier = await run({
				events: [
					{
						type: "response.completed",
						response: {
							id: "resp_u4",
							status: "completed",
							service_tier: "priority",
							usage: { input_tokens: 10, output_tokens: 10, total_tokens: 20 },
						},
					},
				],
				options: { apiKey: token, ...sse },
				model_: { ...model, id: "gpt-5.5" },
			});

			// `streamSimple` maps the neutral reasoning level onto `reasoning_effort`, sending `none` for
			// `off` only when the model reasons.
			scenarios.simple_effort = await run({
				events: [
					{ type: "response.created", response: { id: "resp_s", status: "in_progress" } },
					{ type: "response.completed", response: { id: "resp_s", status: "completed" } },
				],
				options: { apiKey: token, reasoning: "medium", maxTokens: 50, ...sse },
				simple: true,
				model_: {
					...model,
					reasoning: true,
					thinkingLevelMap: { off: "none", low: "low", medium: "medium", high: "high" },
				},
			});

			scenarios.simple_off = await run({
				events: [
					{ type: "response.created", response: { id: "resp_o", status: "in_progress" } },
					{ type: "response.completed", response: { id: "resp_o", status: "completed" } },
				],
				options: { apiKey: token, ...sse },
				simple: true,
				model_: { ...model, reasoning: true, thinkingLevelMap: { off: "none" } },
			});

			scenarios.simple_no_reasoning = await run({
				events: [{ type: "response.completed", response: { id: "resp_nr", status: "completed" } }],
				options: { apiKey: token, ...sse },
				simple: true,
			});

			// A body split at arbitrary byte offsets, including inside a multi-byte character.
			scenarios.chunked_body = await run({
				raw: (() => {
					const text =
						`data: ${JSON.stringify({ type: "response.created", response: { id: "resp_h", status: "in_progress" } })}\n\n` +
						`data: ${JSON.stringify({ type: "response.output_item.added", output_index: 0, item: { type: "message", id: "msg_h", role: "assistant", content: [] } })}\n\n` +
						`data: ${JSON.stringify({ type: "response.output_text.delta", output_index: 0, delta: "héllo" })}\n\n` +
						`data: ${JSON.stringify({ type: "response.completed", response: { id: "resp_h", status: "completed" } })}\n\n`;
					const bytes = new TextEncoder().encode(text);
					const chunks = [];
					for (let index = 0; index < bytes.length; index += 11) chunks.push(bytes.slice(index, index + 11));
					return chunks;
				})(),
				options: { apiKey: token, ...sse },
			});

			// An event with no `type` is skipped, and events after the terminal one are never read.
			scenarios.untyped_and_after_terminal = await run({
				raw: [
					`data: ${JSON.stringify({})}\n\n`,
					`data: ${JSON.stringify({ type: "response.completed", response: { id: "resp_x", status: "completed" } })}\n\n`,
					`data: ${JSON.stringify({ type: "response.output_text.delta", output_index: 0, delta: "late" })}\n\n`,
				],
				options: { apiKey: token, ...sse },
			});

			// `response.output_item.done` without a preceding `added` still opens the block.
			scenarios.item_done_without_added = await run({
				events: [
					{
						type: "response.output_item.done",
						output_index: 0,
						item: {
							type: "message",
							id: "msg_only_done",
							role: "assistant",
							status: "completed",
							content: [{ type: "output_text", text: "direct", annotations: [] }],
						},
					},
					{ type: "response.completed", response: { id: "resp_only_done", status: "completed" } },
				],
				options: { apiKey: token, ...sse },
			});

			// Codex-specific failures: an `error` event (top-level, nested, code-only, bare) and
			// `response.failed`.
			scenarios.error_event = await run({
				raw: [
					`data: ${JSON.stringify({ type: "response.created", response: { id: "resp_e", status: "in_progress" } })}\n\n`,
					`data: ${JSON.stringify({ type: "error", code: "server_error", message: "boom" })}\n\n`,
				],
				options: { apiKey: token, ...sse },
			});

			scenarios.error_event_nested = await run({
				raw: [
					`data: ${JSON.stringify({ type: "error", error: { code: "bad", message: "nested failure" } })}\n\n`,
				],
				options: { apiKey: token, ...sse },
			});

			scenarios.error_event_code_only = await run({
				raw: [`data: ${JSON.stringify({ type: "error", code: "only_code" })}\n\n`],
				options: { apiKey: token, ...sse },
			});

			scenarios.error_event_bare = await run({
				raw: [`data: ${JSON.stringify({ type: "error" })}\n\n`],
				options: { apiKey: token, ...sse },
			});

			scenarios.response_failed = await run({
				events: [
					{ type: "response.created", response: { id: "resp_fail", status: "in_progress" } },
					{
						type: "response.failed",
						response: {
							id: "resp_fail",
							status: "failed",
							error: { code: "invalid_request", message: "bad payload" },
						},
					},
				],
				options: { apiKey: token, ...sse },
			});

			scenarios.response_failed_bare = await run({
				events: [
					{ type: "response.created", response: { id: "resp_fail2", status: "in_progress" } },
					{ type: "response.failed", response: { id: "resp_fail2", status: "failed" } },
				],
				options: { apiKey: token, ...sse },
			});

			scenarios.no_terminal_event = await run({
				events: [
					{ type: "response.created", response: { id: "resp_n", status: "in_progress" } },
					{
						type: "response.output_item.added",
						output_index: 0,
						item: { type: "message", id: "msg_n", role: "assistant", content: [] },
					},
					{ type: "response.output_text.delta", output_index: 0, delta: "partial" },
				],
				options: { apiKey: token, ...sse },
			});

			// A turn that ended on a tool call whose `output_item.done` never arrived is refused.
			scenarios.unfinished_tool_call = await run({
				events: [
					{ type: "response.created", response: { id: "resp_ut", status: "in_progress" } },
					{
						type: "response.output_item.added",
						output_index: 0,
						item: { type: "function_call", id: "fc_ut", call_id: "call_ut", name: "read", arguments: "" },
					},
					{ type: "response.function_call_arguments.delta", output_index: 0, delta: '{"path":' },
					{ type: "response.completed", response: { id: "resp_ut", status: "completed" } },
				],
				options: { apiKey: token, ...sse },
			});

			scenarios.malformed_event = await run({
				raw: ["data: {not json\n\n"],
				options: { apiKey: token, ...sse },
			});

			// HTTP failures: `parseErrorResponse` composes the message, and a ChatGPT usage limit gets the
			// friendly wording with the plan and the reset time.
			scenarios.error_plain_body = await run({
				responses: [{ status: 500, statusText: "Internal Server Error", chunks: ["upstream exploded"] }],
				options: { apiKey: token, ...sse },
			});

			scenarios.error_json_body = await run({
				responses: [
					{
						status: 400,
						statusText: "Bad Request",
						chunks: [JSON.stringify({ error: { code: "invalid_request_error", message: "model not found" } })],
					},
				],
				options: { apiKey: token, ...sse },
			});

			scenarios.error_empty_body = await run({
				responses: [{ status: 503, statusText: "", chunks: [] }],
				options: { apiKey: token, ...sse },
			});

			scenarios.usage_limit = await run({
				responses: [
					{
						status: 429,
						statusText: "Too Many Requests",
						chunks: [
							JSON.stringify({
								error: {
									code: "usage_limit_reached",
									message: "The usage limit has been reached",
									plan_type: "PLUS",
									resets_at: FIXED_NOW / 1000 + 300,
								},
							}),
						],
					},
				],
				options: { apiKey: token, maxRetries: 3, ...sse },
			});

			// A retryable status without a server delay backs off `1000 * 2^attempt`, and the last attempt's
			// body is the one reported.
			scenarios.retry_backoff = await run({
				responses: [
					{ status: 500, statusText: "Internal Server Error", chunks: ["first failure"] },
					{ status: 502, statusText: "Bad Gateway", chunks: ["second failure"] },
					{ status: 400, statusText: "Bad Request", chunks: [JSON.stringify({ error: { message: "gave up" } })] },
				],
				options: { apiKey: token, maxRetries: 2, ...sse },
			});

			// `retry-after-ms` wins over the backoff, and a terminal usage limit is not retried.
			scenarios.retry_after_ms = await run({
				responses: [
					{ status: 503, statusText: "Service Unavailable", headers: { "retry-after-ms": "5" }, chunks: ["later"] },
					{ status: 200, statusText: "OK", events: [] },
				],
				options: { apiKey: token, maxRetries: 1, ...sse },
			});

			// `retry-after-ms` with no number: `Number("")` is 0, so the wait is zero rather than the backoff.
			scenarios.retry_after_ms_empty = await run({
				responses: [
					{ status: 503, statusText: "Service Unavailable", headers: { "retry-after-ms": "" }, chunks: ["later"] },
					{ status: 200, statusText: "OK", events: [] },
				],
				options: { apiKey: token, maxRetries: 1, ...sse },
			});

			// A zero output cap is falsy in the original, so the body carries no `max_output_tokens`.
			scenarios.max_output_tokens_zero = await run({
				events: [{ type: "response.completed", response: { id: "resp_z0", status: "completed" } }],
				options: { apiKey: token, maxTokens: 0, ...sse },
			});

			// A body that is not a stream at all.
			scenarios.no_response_body = await run({
				responses: [{ status: 200, statusText: "OK", bodyless: true }],
				options: { apiKey: token, ...sse },
			});

			// Auth failures.
			scenarios.missing_api_key = await run({ events: [], options: { ...sse } });

			scenarios.invalid_token = await run({
				events: [],
				options: { apiKey: "not-a-jwt", ...sse },
			});

			// A caller header with a `null` value deletes one of the adapter's own.
			scenarios.header_deletion = await run({
				events: [{ type: "response.completed", response: { id: "resp_hd", status: "completed" } }],
				options: { apiKey: token, headers: { accept: null, "x-extra": "  " }, ...sse },
			});

			// A runtime with no `WebSocket` global: the adapter records a transport diagnostic and falls
			// back to SSE. `auto` is the default, so no transport is named here.
			const realWebSocket = globalThis.WebSocket;
			globalThis.WebSocket = undefined;
			try {
				scenarios.websocket_fallback = await run({
					events: [{ type: "response.completed", response: { id: "resp_ws", status: "completed" } }],
					options: { apiKey: token, sessionId: "sess-ws" },
				});
			} finally {
				globalThis.WebSocket = realWebSocket;
			}
		}

		// The one scenario that runs with `node:zlib`'s zstd removed, which is the branch a browser or
		// Vite build takes: the body is the plain JSON and no `content-encoding` is set. The port always
		// has a compressor, so its oracle asserts this request is the one it cannot reproduce.
		scenarios.zstd_unavailable_fallback = await withoutZstd(async () =>
			run({
				events: [{ type: "response.completed", response: { id: "resp_z", status: "completed" } }],
				options: { apiKey: token, ...sse },
			}),
		);

		// `streamSimple` checks for a key before it builds anything, so its failure is thrown rather
		// than reported through the stream.
		let simpleMissingKeyThrown = null;
		try {
			streamSimple(model, normalizeContext(baseContext), {});
		} catch (error) {
			simpleMissingKeyThrown = error instanceof Error ? error.message : String(error);
		}

		return {
			fixedNow: FIXED_NOW,
			token,
			model,
			modelOverrides: Object.fromEntries(
				Object.entries(scenarios)
					.filter(([, entry]) => entry.modelOverride)
					.map(([name, entry]) => [name, entry.modelOverride]),
			),
			context: baseContext,
			simpleMissingKeyThrown,
			scenarios,
		};
	} finally {
		Date.now = realNow;
		globalThis.setTimeout = realSetTimeout;
		Object.defineProperty(performance, "now", {
			value: realPerformanceNow,
			configurable: true,
			writable: true,
		});
	}
}
