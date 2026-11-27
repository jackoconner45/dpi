// Golden values for the OpenAI Responses adapter (api/openai-responses.ts).
//
// The adapter talks through the official `openai` SDK, so the same two wire layers the
// chat-completions suite records are recorded here: the request the SDK builds (URL, sorted header
// list, body text whose member order is `buildParams`'s declaration order) and the event sequence the
// response produces.
//
// The Responses API differs from chat completions in its wire shape, so what is interesting here is
// the *input item list* rather than a message list:
//
//   * `input` holds `message`, `function_call`, `custom_tool_call`, `function_call_output`,
//     `custom_tool_call_output`, `additional_tools`, `tool_search_call`/`tool_search_output` and
//     `configuration_update` items, and the tool declarations live in a top-level `tools` field
//     instead of being folded into a message.
//   * The stream is a sequence of `response.*` events; text, reasoning and tool calls arrive as
//     `.delta` events and are finalised by `response.output_item.done`, and `response.completed` /
//     `response.incomplete` carry the terminal status, usage and output items.
//
// So the scenarios below drive each event the adapter handles, plus the failure paths (a stream
// without a terminal event, `response.failed`, an `error` event, an unfinished tool call), and the
// request-side branches: prompt caching tiers, Sign in with ChatGPT's omitted fields,
// `configuration_update` effort items, strict and grammar tools, and the service-tier price
// multiplier.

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
	const { stream, streamSimple } = await import(`${SOURCE}/api/openai-responses.ts`);
	const { normalizeContext } = await import(`${SOURCE}/utils/transcript.ts`);

	const realNow = Date.now;
	const realPerformanceNow = performance.now;
	Date.now = () => FIXED_NOW;
	Object.defineProperty(performance, "now", { value: () => 0, configurable: true, writable: true });

	try {
		const model = {
			id: "gpt-5",
			name: "GPT-5",
			api: "openai-responses",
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

		// A reasoning summary, then a text answer with an annotation-free message item, then a
		// function call whose arguments arrive in two deltas, all closed by `response.completed`.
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

		scenarios.text_and_tool_call = await run({
			events: textAndToolCall,
			options: { apiKey: "sk-test-key", maxTokens: 100, temperature: 0.5 },
		});

		// The same event stream with `onResponse` observing the response the SDK returned.
		scenarios.observed_response = await run({
			events: textAndToolCall,
			options: { apiKey: "sk-test-key" },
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
			options: { apiKey: "sk-test-key" },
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
			options: { apiKey: "sk-test-key" },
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
			options: { apiKey: "sk-test-key" },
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

		// The full request: prompt caching (explicit mode), a service tier, a tool choice, an effort
		// with a summary, sampling parameters appended last, and a header override.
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
				apiKey: "sk-test-key",
				sessionId: "sess-9",
				cacheRetention: "long",
				maxTokens: 2048,
				temperature: 0.2,
				toolChoice: { type: "function", name: "read" },
				reasoningEffort: "high",
				reasoningSummary: "detailed",
				serviceTier: "flex",
				samplingParams: { top_p: 1, seed: 3 },
				headers: { "x-custom": "1" },
			},
			model_: {
				...model,
				reasoning: true,
				thinkingLevelMap: { high: "high", medium: "medium" },
				compat: { supportsExplicitPromptCacheMode: true },
			},
		});

		// Sign in with ChatGPT (an `sk-`-less key on api.openai.com) rejects the unsupported fields,
		// and also never sends `configuration_update` items.
		scenarios.chatgpt_sign_in = await run({
			events: [{ type: "response.created", response: { id: "resp_c", status: "in_progress" } }, { type: "response.completed", response: { id: "resp_c", status: "completed" } }],
			options: {
				apiKey: "chatgpt-token",
				maxTokens: 2048,
				temperature: 0.2,
				cacheRetention: "long",
				reasoningEffort: "high",
				serviceTier: "priority",
			},
			model_: {
				...model,
				reasoning: true,
				compat: { supportsMidConvoEffort: true, supportsExplicitPromptCacheMode: true },
			},
		});

		// `supportsMidConvoEffort` sends the effort as `configuration_update` items: one before every
		// earlier reply with a recorded level, and one with this request's effort at the end.
		scenarios.configuration_update = await run({
			events: [
				{ type: "response.created", response: { id: "resp_u", status: "in_progress" } },
				{ type: "response.completed", response: { id: "resp_u", status: "completed" } },
			],
			options: { apiKey: "sk-test-key", reasoningEffort: "low" },
			context: {
				messages: [
					{ role: "user", content: "first", timestamp: 1700000000001 },
					{
						role: "assistant",
						content: [{ type: "text", text: "one" }],
						api: "openai-responses",
						provider: "openai",
						model: "gpt-5",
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

		// A tool declaration set with strict mode, a schema the strict rewrite rejects, and a grammar
		// tool that falls back because the provider does not support them.
		scenarios.tool_declarations = await run({
			events: [
				{ type: "response.created", response: { id: "resp_t", status: "in_progress" } },
				{ type: "response.completed", response: { id: "resp_t", status: "completed" } },
			],
			options: { apiKey: "sk-test-key" },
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

		// A transcript with an image, a replayed reasoning item, a text block and a tool call whose
		// id carries the Responses `|` separator, followed by its result.
		scenarios.rich_transcript = await run({
			events: [
				{ type: "response.created", response: { id: "resp_rich", status: "in_progress" } },
				{ type: "response.completed", response: { id: "resp_rich", status: "completed" } },
			],
			options: { apiKey: "sk-test-key" },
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
						api: "openai-responses",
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

		// `response.incomplete` with `max_output_tokens` maps to a `length` stop, and the provider's
		// reason is kept on the message.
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
						incomplete_details: { reason: "max_output_tokens" },
						usage: { input_tokens: 5, output_tokens: 2, total_tokens: 7 },
					},
				},
			],
			options: { apiKey: "sk-test-key" },
		});

		// Any other incomplete reason is an error that names it.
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
			options: { apiKey: "sk-test-key" },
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
				{
					type: "response.completed",
					response: { id: "resp_ph", status: "completed" },
				},
			],
			options: { apiKey: "sk-test-key" },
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
			options: { apiKey: "sk-test-key" },
			model_: { ...model, reasoning: true },
		});

		// Replayed reasoning the API withheld is recorded as a diagnostic; a `turn_boundary` removal is
		// not, because every earlier turn reports one.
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
			options: { apiKey: "sk-test-key" },
		});

		// Usage with a cache breakdown and a reasoning count, which the cost is computed from, and the
		// service tier's multiplier applied on top.
		scenarios.usage_and_tier = await run({
			events: [
				{ type: "response.created", response: { id: "resp_u2", status: "in_progress" } },
				{
					type: "response.completed",
					response: {
						id: "resp_u2",
						status: "completed",
						service_tier: "priority",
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
			options: { apiKey: "sk-test-key", serviceTier: "flex" },
			model_: { ...model, id: "gpt-5.5" },
		});

		// `streamSimple` maps the neutral reasoning level onto `reasoning_effort`, dropping `off`.
		scenarios.simple_effort = await run({
			events: [
				{ type: "response.created", response: { id: "resp_s", status: "in_progress" } },
				{ type: "response.completed", response: { id: "resp_s", status: "completed" } },
			],
			options: { apiKey: "sk-test-key", reasoning: "medium", maxTokens: 50 },
			simple: true,
			model_: {
				...model,
				reasoning: true,
				thinkingLevelMap: { off: "none", low: "low", medium: "medium", high: "high" },
			},
		});

		// `streamSimple` clamps `maxOutputTokens` against the estimated input size, which only shows in
		// the body when the context window is small enough for the clamp to bind.
		scenarios.simple_clamped = await run({
			events: [
				{ type: "response.created", response: { id: "resp_c", status: "in_progress" } },
				{ type: "response.completed", response: { id: "resp_c", status: "completed" } },
			],
			options: { apiKey: "sk-test-key" },
			simple: true,
			model_: { ...model, contextWindow: 8000, maxTokens: 4000 },
			context: {
				messages: [{ role: "user", content: "a".repeat(10000), timestamp: 1700000000000 }],
			},
		});

		scenarios.simple_off = await run({
			events: [
				{ type: "response.created", response: { id: "resp_o", status: "in_progress" } },
				{ type: "response.completed", response: { id: "resp_o", status: "completed" } },
			],
			options: { apiKey: "sk-test-key", reasoning: "high" },
			simple: true,
			model_: {
				...model,
				reasoning: true,
				thinkingLevelMap: { high: null, medium: "medium" },
			},
		});

		// A URL with a double trailing slash keeps it, which is the SDK's concatenation rule.
		scenarios.trailing_slashes = await run({
			events: [
				{ type: "response.created", response: { id: "resp_slash", status: "in_progress" } },
				{ type: "response.completed", response: { id: "resp_slash", status: "completed" } },
			],
			options: { apiKey: "sk-test-key" },
			model_: { ...model, baseUrl: "https://gateway.example/openai//" },
		});

		// A body split at arbitrary byte offsets, including inside a multi-byte character.
		scenarios.chunked_body = await run({
			response: {
				chunks: (() => {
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
			},
			options: { apiKey: "sk-test-key" },
		});

		// Failures.
		scenarios.error_plain_body = await run({
			response: { status: 500, statusText: "Internal Server Error", chunks: ["upstream exploded"] },
			options: { apiKey: "sk-test-key" },
		});

		scenarios.error_json_body = await run({
			response: {
				status: 429,
				statusText: "Too Many Requests",
				chunks: [JSON.stringify({ error: { message: "rate limited", type: "x" } })],
			},
			options: { apiKey: "sk-test-key" },
		});

		scenarios.error_empty_body = await run({
			response: { status: 503, statusText: "", chunks: [] },
			options: { apiKey: "sk-test-key" },
		});

		scenarios.error_mid_stream = await run({
			raw: [
				`data: ${JSON.stringify({ type: "response.created", response: { id: "resp_e", status: "in_progress" } })}\n\n`,
				`data: ${JSON.stringify({ type: "error", code: "server_error", message: "boom" })}\n\n`,
			],
			options: { apiKey: "sk-test-key" },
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
			options: { apiKey: "sk-test-key" },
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
			options: { apiKey: "sk-test-key" },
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
			options: { apiKey: "sk-test-key" },
		});

		scenarios.malformed_event = await run({
			raw: ["data: {not json\n\n"],
			options: { apiKey: "sk-test-key" },
		});

		// Prompt caching: `none` sends the explicit-mode marker, a long tier under explicit mode
		// sends a 30m ttl, and the legacy long tier sends `prompt_cache_retention: "24h"`.
		scenarios.cache_none_explicit = await run({
			events: [{ type: "response.completed", response: { id: "resp_c1", status: "completed" } }],
			options: { apiKey: "sk-test-key", cacheRetention: "none", sessionId: "sess-none" },
			model_: { ...model, compat: { supportsExplicitPromptCacheMode: true } },
		});

		scenarios.cache_long_explicit = await run({
			events: [{ type: "response.completed", response: { id: "resp_c2", status: "completed" } }],
			options: { apiKey: "sk-test-key", cacheRetention: "long", sessionId: "sess-long" },
			model_: { ...model, compat: { supportsExplicitPromptCacheMode: true } },
		});

		scenarios.cache_long_legacy = await run({
			events: [{ type: "response.completed", response: { id: "resp_c3", status: "completed" } }],
			options: { apiKey: "sk-test-key", cacheRetention: "long", sessionId: "sess-legacy" },
		});

		// A long retention the provider does not support sends no retention field, and neither does
		// a short one.
		scenarios.cache_long_unsupported = await run({
			events: [{ type: "response.completed", response: { id: "resp_c4", status: "completed" } }],
			options: { apiKey: "sk-test-key", cacheRetention: "long" },
			model_: { ...model, compat: { supportsLongCacheRetention: false } },
		});

		// A short cap is raised to the API's 16-token floor; a provider without the field omits it.
		scenarios.min_output_tokens = await run({
			events: [{ type: "response.completed", response: { id: "resp_m", status: "completed" } }],
			options: { apiKey: "sk-test-key", maxTokens: 5 },
		});

		scenarios.max_output_tokens_unsupported = await run({
			events: [{ type: "response.completed", response: { id: "resp_m2", status: "completed" } }],
			options: { apiKey: "sk-test-key", maxTokens: 4096 },
			model_: { ...model, compat: { supportsMaxOutputTokens: false } },
		});

		// A preset tool choice is a bare string, and a model's own sampling defaults are appended
		// before the request's overrides.
		scenarios.preset_choice_and_model_sampling = await run({
			events: [{ type: "response.completed", response: { id: "resp_p", status: "completed" } }],
			options: { apiKey: "sk-test-key", toolChoice: { type: "allowed_tools", mode: "auto", tools: [] }, samplingParams: { seed: 7 } },
			model_: { ...model, samplingParams: { temperature: 0.3, top_p: 0.9 } },
		});

		// `xai` includes the encrypted reasoning content without a reasoning block; a `github-copilot`
		// model adds its dynamic headers and skips the `none` effort block.
		scenarios.xai_include = await run({
			events: [{ type: "response.completed", response: { id: "resp_x", status: "completed" } }],
			options: { apiKey: "sk-test-key" },
			model_: { ...model, provider: "xai", baseUrl: "https://api.x.ai/v1", reasoning: true },
		});

		// A mid-conversation system message that adds tools: without `supportsMidConvoSystemMessages`
		// and `supportsAdditionalTools` there is nothing to anchor, and with them the additions are
		// `additional_tools` items.
		scenarios.additional_tools = await run({
			events: [{ type: "response.completed", response: { id: "resp_at", status: "completed" } }],
			options: { apiKey: "sk-test-key" },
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

		// The tool-search flavour of a mid-conversation addition: a client-executed search call and
		// its output, whose declarations carry `defer_loading`.
		scenarios.tool_search = await run({
			events: [{ type: "response.completed", response: { id: "resp_ts", status: "completed" } }],
			options: { apiKey: "sk-test-key" },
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

		// A function call item naming a namespace, which reaches the tool call and the replay item.
		scenarios.namespaced_call = await run({
			events: [
				{ type: "response.created", response: { id: "resp_ns", status: "in_progress" } },
				{
					type: "response.output_item.added",
					output_index: 0,
					item: { type: "function_call", id: "fc_ns", call_id: "call_ns", name: "read", arguments: "", namespace: "fs" },
				},
				{
					type: "response.output_item.done",
					output_index: 0,
					item: {
						type: "function_call",
						id: "fc_ns",
						call_id: "call_ns",
						name: "read",
						arguments: '{"path":"b"}',
						namespace: "fs",
						status: "completed",
					},
				},
				{ type: "response.completed", response: { id: "resp_ns", status: "completed" } },
			],
			options: { apiKey: "sk-test-key" },
		});

		// An assistant message with nothing to send is dropped rather than replayed as an empty item.
		scenarios.empty_assistant_dropped = await run({
			events: [{ type: "response.completed", response: { id: "resp_e2", status: "completed" } }],
			options: { apiKey: "sk-test-key" },
			context: {
				messages: [
					{ role: "user", content: "go", timestamp: 1 },
					{
						role: "assistant",
						content: [{ type: "text", text: "   " }],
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
						stopReason: "stop",
						timestamp: 2,
					},
				],
			},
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
