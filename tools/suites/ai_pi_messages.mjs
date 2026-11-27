// Golden values for the pi-messages adapter (api/pi-messages.ts).
//
// This is the provider that proves the shared plumbing end to end, so the suite records the three
// things a port can get wrong without noticing:
//
//   1. The request: URL, method, headers and body, byte for byte. A real API sees exactly this, and
//      one derived field that differs (an omitted member written as null, a header merged in the
//      wrong order, a trailing slash kept in the URL) changes what a backend receives.
//   2. The events: every wire event is fed through the real adapter and each AssistantMessageEvent it
//      produces is recorded, followed by the terminal message. That covers partial-message growth,
//      content-index validation and tool-call argument reassembly.
//   3. The failures: a non-2xx response with a JSON error body, one with a plain body, an
//      unterminated stream, invalid contentIndex values, and a null data payload that must be
//      skipped.
//
// The transport is replaced with a scripted fetch, which is the same contract the package's own
// tests exercise against a loopback server, without a port. Date.now and performance.now are pinned
// so a timestamp and a durationMs do not change between runs.

const SOURCE = "/home/malachi/pi/packages/ai/src";

// Every message timestamp is this value, and durationMs is 0 because the stream's monotonic origin
// and its reading are the same pinned number.
const FIXED_NOW = 1731000000000;

// Drops diagnostic `stack` fields, the one part of a recorded value a port cannot reproduce: a V8
// stack trace names the original's file and line.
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
	const { stream, streamSimple } = await import(`${SOURCE}/api/pi-messages.ts`);
	const { normalizeContext } = await import(`${SOURCE}/utils/transcript.ts`);

	const realNow = Date.now;
	const realPerformanceNow = performance.now;
	Date.now = () => FIXED_NOW;
	Object.defineProperty(performance, "now", { value: () => 0, configurable: true, writable: true });

	try {
		const usage = {
			input: 10,
			output: 5,
			cacheRead: 2,
			cacheWrite: 0,
			totalTokens: 17,
			cost: { input: 0.1, output: 0.2, cacheRead: 0.02, cacheWrite: 0, total: 0.32 },
		};

		const model = {
			id: "auto",
			name: "Radius Auto",
			api: "pi-messages",
			provider: "radius",
			baseUrl: "http://127.0.0.1:1/v1",
			reasoning: false,
			input: ["text"],
			cost: { input: 1, output: 2, cacheRead: 0.1, cacheWrite: 0.2 },
			contextWindow: 128000,
			maxTokens: 16384,
		};

		const baseContext = {
			messages: [{ role: "user", content: "Hello", timestamp: 1700000000000 }],
		};

		// One scripted response. `chunks` may hold strings or Uint8Arrays; an encoder is applied to
		// strings so a caller can split a body at an arbitrary byte offset.
		const respond = (chunks, { status = 200, statusText = "OK", headers = {} } = {}) => {
			const calls = [];
			const encoder = new TextEncoder();
			const encoded = chunks.map((chunk) => (typeof chunk === "string" ? encoder.encode(chunk) : chunk));
			const responseChunks = encoded.map((chunk) => Buffer.from(chunk).toString("base64"));
			const fetch = async (url, init) => {
				calls.push({
					url: String(url),
					method: init.method,
					// The plain object the adapter built: `providerHeadersToRecord`'s output, whose name
					// case and order are the contract. A `Headers` would lowercase and re-sort it.
					headers: init.headers ?? null,
					headerNames: Object.keys(init.headers ?? {}),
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

		// Runs one scenario through the real adapter and records everything observable.
		const run = async ({ events, raw, options = {}, context = baseContext, response, simple = false }) => {
			const scripted = response ?? (raw !== undefined ? { raw } : {});
			const chunks =
				scripted.raw !== undefined
					? scripted.raw
					: (events ?? scripted.events ?? []).map((event) => `data: ${JSON.stringify(event)}\n\n`);
			const { fetch, calls, responseChunks } = respond(chunks, scripted);
			// The options as data, with the fetch stub removed, so the Rust side can rebuild them.
			const optionsForRecord = JSON.parse(JSON.stringify(options ?? {}));
			const eventStream = simple
				? streamSimple(model, normalizeContext(context), { ...options, fetch })
				: stream(model, normalizeContext(context), { ...options, fetch });
			const observed = [];
			for await (const event of eventStream) {
				observed.push(JSON.parse(JSON.stringify(event)));
			}
			const result = await eventStream.result();
			return {
				request: calls[0] ?? null,
				requestCount: calls.length,
				// The response body the stub returned, base64 per chunk, so the Rust side replays the
				// same bytes and the same chunk boundaries (a decoder's chunking is observable).
				responseChunks,
				// The options this scenario passed, and whether it went through `streamSimple`.
				options: optionsForRecord,
				simple,
				// A JavaScript stack names the original's file and line, which no port can reproduce.
				// Dropped here so the fixture asserts the diagnostics' content, not a vendor path.
				events: stripStacks(observed),
				eventTypes: observed.map((event) => event.type),
				result: stripStacks(JSON.parse(JSON.stringify(result))),
			};
		};

		const scenarios = {};

		// A full response: text, a tool call, then a terminal done carrying usage.
		scenarios.text_and_tool_call = await run({
			events: [
				{ type: "start" },
				{ type: "text_start", contentIndex: 0 },
				{ type: "text_delta", contentIndex: 0, delta: "Hel" },
				{ type: "text_delta", contentIndex: 0, delta: "lo" },
				{ type: "text_end", contentIndex: 0, content: "Hello" },
				{ type: "toolcall_start", contentIndex: 1, id: "call_1", toolName: "read" },
				{ type: "toolcall_delta", contentIndex: 1, delta: '{"path":' },
				{ type: "toolcall_delta", contentIndex: 1, delta: '"a.txt"}' },
				{
					type: "toolcall_end",
					contentIndex: 1,
					toolCall: { type: "toolCall", id: "call_1", name: "read", arguments: { path: "a.txt" } },
				},
				{
					type: "done",
					reason: "toolUse",
					usage,
					responseId: "resp_1",
					responseModel: "claude-opus-5-5",
					providerThinkingLevel: "high",
				},
			],
			options: {
				apiKey: "test-key",
				sessionId: "session-1",
				toolChoice: "auto",
				maxTokens: 100,
				headers: { "x-custom": "1" },
			},
		});

		// Thinking, a redacted block and a text block with a signature.
		scenarios.thinking_and_signatures = await run({
			events: [
				{ type: "start" },
				{ type: "thinking_start", contentIndex: 0 },
				{ type: "thinking_delta", contentIndex: 0, delta: "Let me " },
				{ type: "thinking_delta", contentIndex: 0, delta: "think." },
				{ type: "thinking_end", contentIndex: 0, content: "Let me think.", contentSignature: "sig-1" },
				{ type: "text_start", contentIndex: 1 },
				{ type: "text_delta", contentIndex: 1, delta: "Answer" },
				{ type: "text_end", contentIndex: 1, content: "Answer", contentSignature: "sig-2" },
				{ type: "thinking_start", contentIndex: 2 },
				{ type: "thinking_end", contentIndex: 2, content: "", contentSignature: "opaque", redacted: true },
				{ type: "done", reason: "stop", usage },
			],
			options: { apiKey: "test-key", reasoning: "high" },
		});

		// The full request options, including a forced function choice and debug.
		scenarios.full_options = await run({
			events: [{ type: "done", reason: "stop", usage }],
			options: {
				apiKey: "test-key",
				temperature: 0.7,
				maxTokens: 2048,
				reasoning: "medium",
				cacheRetention: "long",
				sessionId: "sess-9",
				toolChoice: { function: { name: "read" } },
				debug: true,
				env: { PI_CACHE_RETENTION: "short" },
			},
		});

		// An env opt-in fills cacheRetention when the caller left it unset.
		scenarios.cache_retention_from_env = await run({
			events: [{ type: "done", reason: "stop", usage }],
			options: { apiKey: "test-key", env: { PI_CACHE_RETENTION: "long" } },
		});

		// streamSimple forwards the request fields it knows and leaves the rest absent.
		scenarios.stream_simple = await run({
			events: [{ type: "done", reason: "stop", usage }],
			options: { apiKey: "test-key", maxTokens: 32, sessionId: "s-2" },
			simple: true,
		});

		// A server-sent error event is the terminal event, with its usage and metadata.
		scenarios.wire_error_event = await run({
			events: [
				{ type: "start" },
				{ type: "text_start", contentIndex: 0 },
				{ type: "text_delta", contentIndex: 0, delta: "par" },
				{
					type: "error",
					reason: "error",
					usage,
					errorMessage: "Upstream failed",
					responseModel: "claude-opus-5-5",
				},
			],
			options: { apiKey: "test-key" },
		});

		// A null data payload is skipped rather than converted.
		scenarios.null_data_payload = await run({
			events: [{ type: "start" }, null, { type: "done", reason: "stop", usage }],
			options: { apiKey: "test-key" },
		});

		// A data payload is not an event and does not end the stream.
		scenarios.done_sentinel = await run({
			raw: [
				`data: ${JSON.stringify({ type: "start" })}\n\n`,
				`data: ${JSON.stringify({ type: "done", reason: "stop", usage })}\n\n`,
				"data: [DONE]\n\n",
			],
			options: { apiKey: "test-key" },
		});

		// A response split at arbitrary byte offsets, including inside a multi-byte character: seven
		// bytes at a time splits the two-byte e-acute in "hello".
		scenarios.chunked_body = await run({
			response: {
				raw: (() => {
					const text =
						`data: ${JSON.stringify({ type: "text_start", contentIndex: 0 })}\n\n` +
						`data: ${JSON.stringify({ type: "text_delta", contentIndex: 0, delta: "héllo" })}\n\n` +
						`data: ${JSON.stringify({ type: "done", reason: "stop", usage })}\n\n`;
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

		// Failures. Each is recorded with the message a caller reads and any diagnostic.
		scenarios.error_json_body = await run({
			response: {
				status: 401,
				statusText: "Unauthorized",
				raw: [JSON.stringify({ error: { message: "Token expired", code: "unauthorized" } })],
			},
			options: { apiKey: "stale" },
		});

		scenarios.error_plain_body = await run({
			response: { status: 502, statusText: "Bad Gateway", raw: ["upstream is down"] },
			options: { apiKey: "test-key" },
		});

		scenarios.error_empty_body = await run({
			response: { status: 500, statusText: "", raw: [] },
			options: { apiKey: "test-key" },
		});

		scenarios.missing_terminal_event = await run({
			events: [
				{ type: "start" },
				{ type: "text_start", contentIndex: 0 },
				{ type: "text_delta", contentIndex: 0, delta: "partial" },
			],
			options: { apiKey: "test-key" },
		});

		// The content-index guard: a start past the next block, a proto key, an end with a proto key, a
		// delta with no block, a negative index and a fractional one.
		scenarios.invalid_content_indexes = [];
		for (const events of [
			[{ type: "text_start", contentIndex: 4294967000 }],
			[{ type: "text_start", contentIndex: "__proto__" }],
			[
				{ type: "text_start", contentIndex: 0 },
				{ type: "toolcall_end", contentIndex: "__proto__", toolCall: { polluted: true } },
			],
			[{ type: "text_delta", contentIndex: 0, delta: "x" }],
			[{ type: "text_start", contentIndex: -1 }],
			[{ type: "text_start", contentIndex: 1.5 }],
		]) {
			scenarios.invalid_content_indexes.push(
				await run({
					events: [{ type: "start" }, ...events, { type: "done", reason: "stop", usage }],
					options: { apiKey: "test-key" },
				}),
			);
		}

		// No API key: the message names the provider and no request is made.
		scenarios.missing_api_key = await run({ events: [], options: {} });

		return {
			// The pinned clock, so a reader can tell the timestamps are not live values.
			fixedNow: FIXED_NOW,
			// The model, context and usage the scenarios share, recorded so the Rust side replays the
			// same inputs instead of re-deriving them.
			model,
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
