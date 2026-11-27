// Golden values for the Vertex adapter (api/google-vertex.ts) over api/google-shared.ts.
//
// Vertex is the second half of the Google family and shares the whole request/stream layer with
// Gemini, so this suite exists to pin the parts that differ:
//
//   1. The endpoint: `publishers/google/models/<id>`, the `v1` version segment that is only dropped
//      when the model's own base URL already carries one, and the `{location}` template that falls
//      back to the SDK's default host.
//   2. The credential branch. An API key sends `x-goog-api-key`; without one the adapter resolves a
//      project and a location, and each missing piece is its own message. The ADC exchange itself
//      cannot be recorded (it needs real credentials), so what is recorded is its failure.
//   3. The `*ToVertex` converters, which order `functionCall` as the caller built it and
//      `functionResponse` as `{id, name, parts, response}` - both differ from Gemini's.

import { registerHooks } from "node:module";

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
	const { stream, streamSimple } = await import(`${SOURCE}/api/google-vertex.ts`);
	const { normalizeContext } = await import(`${SOURCE}/utils/transcript.ts`);

	const realNow = Date.now;
	const realPerformanceNow = performance.now;
	Date.now = () => FIXED_NOW;
	Object.defineProperty(performance, "now", { value: () => 0, configurable: true, writable: true });

	try {
		const model = {
			id: "gemini-2.5-flash",
			name: "Gemini 2.5 Flash",
			api: "google-vertex",
			provider: "google-vertex",
			// The catalog's placeholder endpoint: the `{location}` template means "use the SDK's own
			// host", which is what a real Vertex model carries.
			baseUrl: "https://{location}-aiplatform.googleapis.com",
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

		scenarios.text_only = await run({
			events: [
				{ candidates: [{ content: { parts: [{ text: "Hel" }, { text: "lo" }], role: "model" } }] },
				{
					candidates: [{ content: { parts: [{ text: "" }], role: "model" }, finishReason: "STOP" }],
					usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 2, totalTokenCount: 12 },
					responseId: "resp-v1",
				},
			],
			options: { apiKey: "test-key" },
		});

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
				{ candidates: [{ content: { parts: [{ text: "think.", thought: true }], role: "model" } }] },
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
				{ candidates: [{ finishReason: "STOP" }] },
			],
			options: { apiKey: "test-key" },
		});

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

		scenarios.full_options = await run({
			events: [{ candidates: [{ finishReason: "STOP" }] }],
			options: {
				apiKey: "test-key",
				temperature: 0.5,
				maxTokens: 100,
				toolChoice: "none",
				thinking: { enabled: true, budgetTokens: 2048 },
				headers: { "x-custom": "1" },
			},
		});

		scenarios.stream_simple_budget = await run({
			events: [{ candidates: [{ finishReason: "STOP" }] }],
			options: { apiKey: "test-key", reasoning: "medium" },
			simple: true,
		});

		scenarios.stream_simple_level = await run({
			events: [{ candidates: [{ finishReason: "STOP" }] }],
			options: { apiKey: "test-key", reasoning: "high" },
			simple: true,
			model_: { ...model, id: "gemini-3-pro-preview" },
		});

		scenarios.tool_declarations = await run({
			events: [{ candidates: [{ finishReason: "STOP" }] }],
			options: { apiKey: "test-key", toolChoice: "any" },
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
								},
								constrainedSampling: { type: "json_schema", strict: "require" },
							},
						],
						timestamp: 0,
					},
					{ role: "user", content: "Hello", timestamp: 1700000000000 },
				],
			},
			model_: { ...model, id: "gemini-3-pro-preview" },
		});

		// The converters' own key order: `functionCall` keeps the caller's `{name, args, id}` and
		// `functionResponse` is written `{id, name, parts, response}`.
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
						api: "google-vertex",
						provider: "google-vertex",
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
						api: "google-vertex",
						provider: "google-vertex",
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

		scenarios.tool_result_image_multimodal = await run({
			events: [{ candidates: [{ finishReason: "STOP" }] }],
			options: { apiKey: "test-key" },
			context: {
				messages: [
					{ role: "user", content: "go", timestamp: 1700000000000 },
					{
						role: "assistant",
						content: [{ type: "toolCall", id: "call_1", name: "read", arguments: { path: "a" } }],
						api: "google-vertex",
						provider: "google-vertex",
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

		// A base URL that already names a version: the adapter drops its own `v1`.
		scenarios.custom_base_url_with_version = await run({
			events: [{ candidates: [{ finishReason: "STOP" }] }],
			options: { apiKey: "test-key" },
			model_: { ...model, baseUrl: "https://proxy.example.com/v1" },
		});

		// A base URL without one keeps the adapter's `v1`, appended after the collection path.
		scenarios.custom_base_url_without_version = await run({
			events: [{ candidates: [{ finishReason: "STOP" }] }],
			options: { apiKey: "test-key" },
			model_: { ...model, baseUrl: "https://proxy.example.com/genai" },
		});

		// Credential resolution. Each missing piece has its own message and none of them sends.
		scenarios.missing_credentials = await run({ events: [], options: {} });

		scenarios.missing_project = await run({
			events: [],
			options: { location: "us-central1" },
		});

		scenarios.missing_location = await run({
			events: [],
			options: { project: "my-project" },
		});

		// A placeholder key is not a key, so it falls through to the credential branch.
		scenarios.placeholder_api_key = await run({
			events: [],
			options: { apiKey: "<api-key>", project: "my-project" },
		});

		// The marker the agent uses for "the credentials are Vertex's own".
		scenarios.credentials_marker = await run({
			events: [],
			options: { apiKey: "gcp-vertex-credentials", project: "my-project" },
		});

		// A whitespace-only key is no key either.
		scenarios.blank_api_key = await run({
			events: [],
			options: { apiKey: "   ", project: "my-project", location: "us-central1" },
		});

		// Failures that do not depend on credentials.
		scenarios.prompt_blocked = await run({
			events: [
				{
					promptFeedback: {
						blockReason: "SAFETY",
						safetyRatings: [{ category: "HARM_CATEGORY_HATE_SPEECH", probability: "HIGH" }],
					},
				},
			],
			options: { apiKey: "test-key" },
		});

		scenarios.no_finish_reason = await run({
			events: [{ candidates: [{ content: { parts: [{ text: "hi" }] } }] }],
			options: { apiKey: "test-key" },
		});

		scenarios.in_stream_error = await run({
			raw: [
				`data: ${JSON.stringify({ error: { code: 429, message: "quota", status: "RESOURCE_EXHAUSTED" } })}\n\n`,
			],
			options: { apiKey: "test-key" },
		});

		scenarios.http_error_json = await run({
			response: {
				status: 400,
				statusText: "Bad Request",
				headers: { "content-type": "application/json" },
				raw: [JSON.stringify({ error: { code: 400, message: "bad", status: "INVALID_ARGUMENT" } })],
			},
			options: { apiKey: "test-key" },
		});

		scenarios.unknown_finish_reason = await run({
			events: [{ candidates: [{ content: { parts: [] }, finishReason: "SOMETHING_NEW" }] }],
			options: { apiKey: "test-key" },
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
