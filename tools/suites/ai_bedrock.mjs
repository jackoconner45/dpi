// Golden values for the Bedrock ConverseStream adapter (api/bedrock-converse-stream.ts).
//
// The adapter has no wire layer of its own: it hands a command to
// `@aws-sdk/client-bedrock-runtime`, and the SDK serialises the body, signs it with SigV4,
// builds the URL from the endpoint and region, and decodes the `application/vnd.amazon.eventstream`
// reply. All of that is part of the request and the events a caller sees, so the port has to carry
// it, and this suite records it through the SDK rather than around it.
//
// ## How the SDK is intercepted
//
// The adapter only installs a request handler of its own on two branches: a proxy in the
// environment, or `AWS_BEDROCK_FORCE_HTTP1=1`. Both construct
// `NodeHttpHandler` from `@smithy/node-http-handler`, so this suite substitutes that one export
// with a stub (`registerHooks` rewrites the specifier; the stub is written to a temp file because
// the AWS client is CommonJS and `require()` cannot load a `data:` URL). The stub collects the
// `HttpRequest` the SDK hands the transport - after serialisation, after the retry middleware set
// `amz-sdk-invocation-id`/`amz-sdk-request`, and after SigV4 signed it - and answers with a
// scripted `HttpResponse`. Everything between the adapter and that seam is the real
// implementation: the command schema, the JSON serialiser, the signer, the endpoint resolver and
// the event-stream decoder.
//
// Three inputs are pinned so the recording is reproducible:
//
//   * `Date` is replaced by a subclass whose no-argument constructor and `now()` return
//     `FIXED_NOW`. SigV4 reads the signing date from `new Date()`, so the `x-amz-date` and the
//     signature depend on it.
//   * `crypto.randomUUID` returns a fixed value: the retry middleware stamps
//     `amz-sdk-invocation-id` with a random UUID and *signs* it, so a random value would make every
//     signature differ.
//   * The event-stream frames are built with the SDK's own `EventStreamCodec`
//     (`@smithy/core/event-streams`), so the bytes are exactly the framing the decoder under test
//     has to accept - CRCs, header encodings and all - instead of a second hand-written encoder.
//
// `user-agent` is the one header recorded but not compared (see the port's `bedrock` module docs):
// it names the JS runtime, the host kernel and the Node version, which a Rust client cannot
// truthfully send. `x-amz-user-agent` *is* compared, and it is signed, so the signature covers it.
//
// ## What each scenario records
//
//   * `requests`: every request the SDK built - method, protocol, hostname, port, path, query, the
//     header list in wire order, the body text, and the SigV4 canonical request that was signed.
//   * `chunks`: the response body bytes per request, base64, chunk boundaries preserved so a frame
//     split across chunks is part of the test.
//   * `events`, `eventTypes`, `result`: what the adapter pushed and the message it settled on.
//   * `providerStreamEventNames`/`providerStreamEvents`: what `onProviderStreamEvent` saw, which is
//     the SDK's decoded union member before the adapter normalises it.
//   * `onResponseCalls`/`capturedPayload`: the two observing hooks, when a scenario uses them.

import { registerHooks } from "node:module";
import { createRequire } from "node:module";
import { unlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const require = createRequire("/home/malachi/pi/node_modules/");

// The stub for `@smithy/node-http-handler`: pass the untouched exports through and replace the
// handler the adapter constructs. CommonJS, because the AWS client loads that module with
// `require()`.
const HANDLER_STUB = `
const real = require("/home/malachi/pi/node_modules/@smithy/node-http-handler/dist-cjs/index.js");
exports.streamCollector = real.streamCollector;
exports.NodeHttp2Handler = real.NodeHttp2Handler;
exports.DEFAULT_REQUEST_TIMEOUT = real.DEFAULT_REQUEST_TIMEOUT;
exports.NodeHttpHandler = class NodeHttpHandler {
	constructor(options) {
		this.options = options;
	}
	async handle(request) {
		return globalThis.__bedrockHandle(request);
	}
	destroy() {}
};
`;

const stubPath = join(tmpdir(), `pi-bedrock-suite-${process.pid}.cjs`);
writeFileSync(stubPath, HANDLER_STUB);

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
		if (specifier === "@smithy/node-http-handler") {
			return { url: new URL(`file://${stubPath}`).href, shortCircuit: true };
		}
		return nextResolve(specifier, context);
	},
});

const SOURCE = "/home/malachi/pi/packages/ai/src";
const FIXED_NOW = 1731000000000;
const FIXED_INVOCATION_ID = "11111111-2222-4333-8444-555555555555";

// Values every scenario uses so the signature covers fixed bytes.
const SIGNING_ENV = {
	AWS_BEDROCK_FORCE_HTTP1: "1",
	AWS_ACCESS_KEY_ID: "AKIDEXAMPLE",
	AWS_SECRET_ACCESS_KEY: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
	AWS_SESSION_TOKEN: "session-token",
	AWS_REGION: "us-east-1",
};

const { EventStreamCodec } = require("/home/malachi/pi/node_modules/@smithy/core/dist-cjs/submodules/event-streams/index.js");
const { SignatureV4, getCanonicalHeaders, getPayloadHash } = require("/home/malachi/pi/node_modules/@smithy/signature-v4/dist-cjs/index.js");
const { Sha256 } = require("/home/malachi/pi/node_modules/@smithy/core/dist-cjs/submodules/checksum/index.js");

const encoder = new TextEncoder();
const codec = new EventStreamCodec(encoder, (text) => encoder.encode(text));

/// One `application/vnd.amazon.eventstream` frame, encoded by the SDK's own codec.
function frame(eventType, body, messageType = "event") {
	const headers = { ":content-type": { type: "string", value: "application/json" } };
	if (messageType === "event") {
		headers[":event-type"] = { type: "string", value: eventType };
		headers[":message-type"] = { type: "string", value: messageType };
	} else if (messageType === "exception") {
		headers[":exception-type"] = { type: "string", value: eventType };
		headers[":message-type"] = { type: "string", value: messageType };
	} else {
		headers[":error-code"] = { type: "string", value: eventType };
		headers[":error-message"] = { type: "string", value: body };
		headers[":message-type"] = { type: "string", value: messageType };
	}
	const bytes = messageType === "event" ? encoder.encode(JSON.stringify(body)) : encoder.encode(body);
	return Buffer.from(codec.encode({ headers, body: bytes }));
}

/// The union member name a decoded event item carries, which is what the adapter switches on.
function eventName(item) {
	return Object.keys(item).find((key) => key !== "__type");
}

/// A JSON-friendly copy: `Uint8Array` becomes the base64 the wire carried, so a redacted payload is
/// comparable between the SDK item and the port's own decoded item.
function plain(value) {
	if (value instanceof Uint8Array) return Buffer.from(value).toString("base64");
	if (Array.isArray(value)) return value.map(plain);
	if (value === null || typeof value !== "object") return value;
	const copy = {};
	for (const [key, inner] of Object.entries(value)) copy[key] = plain(inner);
	return copy;
}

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

/// The SigV4 canonical request the SDK signed, recomputed from the request it left behind.
///
/// The signed request keeps every header the signer added (`x-amz-date`, the session token, the
/// payload hash) and drops none, so `getCanonicalHeaders` over it yields exactly the signed set.
function canonicalRequestOf(request) {
	const signer = new SignatureV4({
		credentials: { accessKeyId: "unused", secretAccessKey: "unused" },
		region: "unused",
		service: "bedrock",
		sha256: Sha256,
	});
	const signable = {
		method: request.method,
		hostname: request.hostname,
		path: request.path,
		query: request.query,
		headers: request.headers,
	};
	const canonicalHeaders = getCanonicalHeaders(signable);
	return signer.createCanonicalRequest(signable, canonicalHeaders, request.headers["x-amz-content-sha256"] ?? getPayloadHash(signable, Sha256));
}

export async function generate() {
	const { stream, streamSimple } = await import(`${SOURCE}/api/bedrock-converse-stream.ts`);
	const { normalizeContext } = await import(`${SOURCE}/utils/transcript.ts`);

	const realNow = Date.now;
	const realDate = globalThis.Date;
	const realRandomUUID = globalThis.crypto.randomUUID;
	const realPerformanceNow = performance.now;
	globalThis.Date = class FrozenDate extends realDate {
		constructor(...args) {
			// `new Date()` is the signing date; `new Date(ms)` keeps its argument.
			if (args.length === 0) super(FIXED_NOW);
			else super(...args);
		}
		static now() {
			return FIXED_NOW;
		}
	};
	Date.now = () => FIXED_NOW;
	globalThis.crypto.randomUUID = () => FIXED_INVOCATION_ID;
	Object.defineProperty(performance, "now", { value: () => 0, configurable: true, writable: true });

	const script = { responses: [], requests: [], providerStreamEvents: [], onResponseCalls: [], capturedPayload: null };
	globalThis.__bedrockHandle = async (request) => {
		let bodyText;
		if (typeof request.body === "string") {
			bodyText = request.body;
		} else if (typeof request.body?.[Symbol.asyncIterator] === "function") {
			const pieces = [];
			for await (const chunk of request.body) pieces.push(Buffer.from(chunk));
			bodyText = Buffer.concat(pieces).toString("utf8");
		} else {
			bodyText = String(request.body);
		}
		const recorded = {
			method: request.method,
			protocol: request.protocol,
			hostname: request.hostname,
			port: request.port ?? null,
			path: request.path,
			query: { ...request.query },
			headers: Object.entries(request.headers).map(([name, value]) => [name, value]),
			bodyText,
		};
		recorded.canonicalRequest = canonicalRequestOf({
			method: request.method,
			hostname: request.hostname,
			path: request.path,
			query: request.query,
			headers: request.headers,
		});
		script.requests.push(recorded);

		const index = Math.min(script.requests.length - 1, script.responses.length - 1);
		const response = script.responses[index];
		const { Readable } = require("node:stream");
		return {
			response: {
				statusCode: response.status,
				headers: response.headers,
				body: Readable.from(response.chunks.map((chunk) => Buffer.from(chunk))),
			},
		};
	};

	const encoderChunks = (chunks) => chunks.map((chunk) => Buffer.from(chunk).toString("base64"));

	/// Runs one scenario and records what a caller can observe.
	const run = async ({ model, context, options = {}, simple = false, responses, hooks = {}, abort = null }) => {
		script.responses = responses.map((response) => ({
			status: response.status ?? 200,
			headers: response.headers ?? { "content-type": "application/vnd.amazon.eventstream" },
			chunks: response.chunks,
		}));
		script.requests = [];
		script.providerStreamEvents.length = 0;
		script.onResponseCalls.length = 0;
		script.capturedPayload = null;

		const controller = new AbortController();
		if (abort === "before") controller.abort();
		const streamOptions = {
			...options,
			...(hooks.providerStreamEvent && {
				onProviderStreamEvent: (item) => {
					script.providerStreamEvents.push(plain(item));
				},
			}),
			...(hooks.payload && {
				onPayload: (payload) => {
					script.capturedPayload = JSON.parse(JSON.stringify(payload));
					return payload;
				},
			}),
			...(hooks.response && {
				onResponse: (response) => {
					script.onResponseCalls.push(JSON.parse(JSON.stringify(response)));
				},
			}),
			...(abort !== null && { signal: controller.signal }),
		};
		const record = {
			model: JSON.parse(JSON.stringify(model)),
			context: JSON.parse(JSON.stringify(context)),
			options: JSON.parse(JSON.stringify(options)),
			simple,
			hooks: {
				payload: Boolean(hooks.payload),
				response: Boolean(hooks.response),
				providerStreamEvent: Boolean(hooks.providerStreamEvent),
			},
			abort,
			responses: script.responses.map((response) => ({
				status: response.status,
				headers: response.headers,
				chunks: encoderChunks(response.chunks),
			})),
			requests: [],
			capturedPayload: null,
			onResponseCalls: [],
			providerStreamEvents: [],
			providerStreamEventNames: [],
			events: [],
			eventTypes: [],
			result: null,
			thrown: null,
		};

		let streamed;
		try {
			streamed = (simple ? streamSimple : stream)(model, normalizeContext(context), streamOptions);
		} catch (error) {
			record.thrown = { name: error.name, message: error.message };
			return record;
		}
		const events = [];
		for await (const event of streamed) events.push(JSON.parse(JSON.stringify(event)));
		const result = await streamed.result();

		// Copied, not aliased: the script arrays are reset per scenario.
		record.requests = JSON.parse(JSON.stringify(script.requests));
		record.capturedPayload = script.capturedPayload;
		record.onResponseCalls = JSON.parse(JSON.stringify(script.onResponseCalls));
		record.providerStreamEvents = JSON.parse(JSON.stringify(script.providerStreamEvents));
		record.providerStreamEventNames = script.providerStreamEvents.map(eventName);
		record.events = stripStacks(events);
		record.eventTypes = events.map((event) => event.type);
		record.result = stripStacks(JSON.parse(JSON.stringify(result)));
		return record;
	};

	try {
		const claude = {
			id: "us.anthropic.claude-sonnet-4-5-20250929-v1:0",
			name: "Claude Sonnet 4.5 (US)",
			api: "bedrock-converse-stream",
			provider: "amazon-bedrock",
			baseUrl: "https://bedrock-runtime.us-east-1.amazonaws.com",
			reasoning: true,
			input: ["text", "image"],
			cost: { input: 3, output: 15, cacheRead: 0.3, cacheWrite: 3.75 },
			contextWindow: 200000,
			maxTokens: 64000,
			compat: { supportsStrictMode: true },
		};
		const opus48 = {
			...claude,
			id: "global.anthropic.claude-opus-4-8-v1",
			name: "Claude Opus 4.8 (Global)",
			baseUrl: "https://bedrock-runtime.us-east-1.amazonaws.com",
		};
		const gpt56 = {
			id: "global.openai.gpt-5.6-terra",
			name: "GPT-5.6 Terra (Global)",
			api: "bedrock-converse-stream",
			provider: "amazon-bedrock",
			baseUrl: "https://bedrock-runtime.ap-northeast-1.amazonaws.com",
			reasoning: true,
			input: ["text"],
			cost: { input: 1.25, output: 10, cacheRead: 0.125, cacheWrite: 0 },
			contextWindow: 400000,
			maxTokens: 128000,
		};
		const nova = {
			...claude,
			id: "amazon.nova-lite-v1:0",
			name: "Nova Lite",
			reasoning: false,
			compat: undefined,
		};

		const hello = { messages: [{ role: "user", content: "Hello", timestamp: 1700000000000 }] };
		const helloWithSystem = {
			systemPrompt: "You are helpful.",
			messages: [{ role: "user", content: "Hello", timestamp: 1700000000000 }],
		};

		// One complete text turn: start, two deltas, stop, `message_stop`, then usage. The usage
		// carries 1h and 5m cache details, which is what the adapter prices separately.
		const textFrames = [
			frame("messageStart", { role: "assistant" }),
			frame("contentBlockDelta", { contentBlockIndex: 0, delta: { text: "Hel" } }),
			frame("contentBlockDelta", { contentBlockIndex: 0, delta: { text: "lo" } }),
			frame("contentBlockStop", { contentBlockIndex: 0 }),
			frame("messageStop", { stopReason: "end_turn" }),
			frame(
				"metadata",
				{
					usage: {
						inputTokens: 100,
						outputTokens: 5,
						totalTokens: 105,
						cacheReadInputTokens: 30,
						cacheWriteInputTokens: 40,
						cacheDetails: [
							{ ttl: "1h", inputTokens: 15 },
							{ ttl: "5m", inputTokens: 25 },
						],
					},
				},
			),
		];

		const toolFrames = [
			frame("messageStart", { role: "assistant" }),
			frame("contentBlockStart", { contentBlockIndex: 0, start: { toolUse: { toolUseId: "tool-1", name: "read" } } }),
			frame("contentBlockDelta", { contentBlockIndex: 0, delta: { toolUse: { input: '{"path":' } } }),
			frame("contentBlockDelta", { contentBlockIndex: 0, delta: { toolUse: { input: '"/a.txt"}' } } }),
			frame("contentBlockStop", { contentBlockIndex: 0 }),
			frame("messageStop", { stopReason: "tool_use" }),
		];

		const thinkingFrames = [
			frame("messageStart", { role: "assistant" }),
			frame("contentBlockDelta", { contentBlockIndex: 0, delta: { reasoningContent: { text: "Let me " } } }),
			frame("contentBlockDelta", { contentBlockIndex: 0, delta: { reasoningContent: { text: "think." } } }),
			frame("contentBlockDelta", { contentBlockIndex: 0, delta: { reasoningContent: { signature: "sig-" } } }),
			frame("contentBlockDelta", { contentBlockIndex: 0, delta: { reasoningContent: { signature: "abc" } } }),
			frame("contentBlockStop", { contentBlockIndex: 0 }),
			frame("contentBlockDelta", { contentBlockIndex: 1, delta: { text: "Answer." } }),
			frame("contentBlockStop", { contentBlockIndex: 1 }),
			frame("messageStop", { stopReason: "end_turn" }),
		];

		const scenarios = {};

		scenarios.text_stream = await run({
			model: claude,
			context: hello,
			options: { cacheRetention: "none", env: SIGNING_ENV },
			responses: [{ chunks: textFrames }],
			hooks: { response: true, providerStreamEvent: true },
		});

		scenarios.tool_use = await run({
			model: claude,
			context: {
				messages: [{ role: "user", content: "Read a.txt", timestamp: 1700000000000 }],
				tools: [
					{
						name: "read",
						description: "Read a file",
						parameters: {
							type: "object",
							properties: { path: { type: "string" } },
							required: ["path"],
							additionalProperties: false,
						},
						constrainedSampling: { type: "json_schema", strict: "require" },
					},
					{
						name: "list",
						description: "List files",
						parameters: { type: "object", properties: {}, additionalProperties: false },
						constrainedSampling: { type: "json_schema", strict: "prefer" },
					},
				],
			},
			options: { cacheRetention: "none", env: SIGNING_ENV, toolChoice: "any", requestMetadata: { team: "a" } },
			responses: [{ chunks: toolFrames }],
			hooks: { providerStreamEvent: true },
		});

		scenarios.adaptive_thinking = await run({
			model: opus48,
			context: hello,
			options: { cacheRetention: "none", env: SIGNING_ENV, reasoning: "xhigh", maxTokens: 4096, temperature: 0.25 },
			responses: [{ chunks: thinkingFrames }],
		});

		scenarios.redacted_reasoning = await run({
			model: gpt56,
			context: hello,
			options: { cacheRetention: "none", env: SIGNING_ENV },
			responses: [
				{
					chunks: [
						frame("messageStart", { role: "assistant" }),
						frame("contentBlockDelta", { contentBlockIndex: 0, delta: { reasoningContent: { redactedContent: Buffer.from([1, 2, 3, 4]).toString("base64") } } }),
						frame("contentBlockDelta", { contentBlockIndex: 0, delta: { reasoningContent: { redactedContent: Buffer.from([5, 6]).toString("base64") } } }),
						frame("contentBlockDelta", { contentBlockIndex: 1, delta: { text: "done" } }),
						frame("contentBlockStop", { contentBlockIndex: 1 }),
						frame("messageStop", { stopReason: "end_turn" }),
					],
				},
			],
			hooks: { providerStreamEvent: true },
		});

		// The same bytes as `text_stream`, delivered so that a frame header, a body and a CRC each
		// straddle a chunk boundary.
		const joined = Buffer.concat(textFrames);
		scenarios.split_frames = await run({
			model: claude,
			context: hello,
			options: { cacheRetention: "none", env: SIGNING_ENV },
			responses: [
				{
					chunks: [
						joined.subarray(0, 5),
						joined.subarray(5, 13),
						joined.subarray(13, 41),
						joined.subarray(41, joined.length - 3),
						joined.subarray(joined.length - 3),
					],
				},
			],
		});

		scenarios.exception_frame = await run({
			model: claude,
			context: hello,
			options: { cacheRetention: "none", env: SIGNING_ENV },
			responses: [
				{
					chunks: [
						frame("messageStart", { role: "assistant" }),
						frame("contentBlockDelta", { contentBlockIndex: 0, delta: { text: "par" } }),
						frame("throttlingException", JSON.stringify({ message: "Too many requests, please wait." }), "exception"),
					],
				},
			],
			hooks: { providerStreamEvent: true },
		});

		scenarios.error_frame = await run({
			model: claude,
			context: hello,
			options: { cacheRetention: "none", env: SIGNING_ENV },
			responses: [
				{
					chunks: [
						frame("messageStart", { role: "assistant" }),
						frame("ModelStreamErrorException", "Model stream terminated unexpectedly.", "error"),
					],
				},
			],
		});

		scenarios.guardrail_stop = await run({
			model: claude,
			context: hello,
			options: { cacheRetention: "none", env: SIGNING_ENV },
			responses: [
				{
					chunks: [
						frame("messageStart", { role: "assistant" }),
						frame("contentBlockDelta", { contentBlockIndex: 0, delta: { text: "nope" } }),
						frame("contentBlockStop", { contentBlockIndex: 0 }),
						frame("messageStop", { stopReason: "guardrail_intervened" }),
					],
				},
			],
		});

		scenarios.no_stop_reason = await run({
			model: claude,
			context: hello,
			options: { cacheRetention: "none", env: SIGNING_ENV },
			responses: [
				{
					chunks: [
						frame("messageStart", { role: "assistant" }),
						frame("contentBlockDelta", { contentBlockIndex: 0, delta: { text: "half" } }),
					],
				},
			],
		});

		scenarios.bearer_token = await run({
			model: claude,
			context: hello,
			options: { cacheRetention: "none", env: SIGNING_ENV, apiKey: "bedrock-api-key" },
			responses: [{ chunks: textFrames }],
		});

		scenarios.skip_auth = await run({
			model: claude,
			context: hello,
			options: { cacheRetention: "none", env: { ...SIGNING_ENV, AWS_BEDROCK_SKIP_AUTH: "1" } },
			responses: [{ chunks: textFrames }],
		});

		scenarios.arn_model_id = await run({
			model: { ...claude, id: "arn:aws:bedrock:us-west-2:123456789012:application-inference-profile/abc123" },
			context: hello,
			options: { cacheRetention: "none", env: SIGNING_ENV },
			responses: [{ chunks: textFrames }],
		});

		scenarios.custom_endpoint = await run({
			model: { ...claude, baseUrl: "https://gateway.example.com/bedrock/" },
			context: hello,
			options: { cacheRetention: "none", env: SIGNING_ENV },
			responses: [{ chunks: textFrames }],
		});

		scenarios.rich_context = await run({
			model: claude,
			context: {
				systemPrompt: "You are helpful.",
				messages: [
					{
						role: "user",
						content: [
							{ type: "text", text: "What is in this file?" },
							{ type: "image", data: "QUJD", mimeType: "image/png" },
						],
						timestamp: 1700000000000,
					},
					{
						role: "assistant",
						content: [
							{ type: "text", text: "Reading it." },
							{ type: "toolCall", id: "call-1", name: "read", arguments: { path: "/a.txt" } },
						],
						api: "bedrock-converse-stream",
						provider: "amazon-bedrock",
						model: claude.id,
						usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } },
						stopReason: "toolUse",
						timestamp: 1700000000001,
					},
					{
						role: "toolResult",
						toolCallId: "call-1",
						toolName: "read",
						content: [
							{ type: "text", text: "failed" },
							{ type: "image", data: "R0hJ", mimeType: "image/jpeg" },
						],
						isError: true,
						timestamp: 1700000000002,
					},
				],
			},
			options: { cacheRetention: "long", env: SIGNING_ENV, temperature: 0.5, headers: { "x-custom": "v", authorization: "evil", host: "evil" } },
			responses: [{ chunks: textFrames }],
		});

		// The adapter's own retry: Bedrock checks strict tool schemas before streaming, so a
		// rejection about the grammar is retried once with the preferred-strict tools downgraded.
		scenarios.strict_tool_fallback = await run({
			model: claude,
			context: {
				messages: [{ role: "user", content: "Read a.txt", timestamp: 1700000000000 }],
				tools: [
					{
						name: "read",
						description: "Read a file",
						parameters: {
							type: "object",
							properties: { path: { type: "string" }, mode: { anyOf: [{ type: "string" }, { type: "number" }] } },
							required: ["path", "mode"],
							additionalProperties: false,
						},
						constrainedSampling: { type: "json_schema", strict: "prefer" },
					},
				],
			},
			options: { cacheRetention: "none", env: SIGNING_ENV, sessionId: "session-1" },
			responses: [
				{
					status: 400,
					headers: {
						"content-type": "application/json",
						"x-amzn-errortype": "ValidationException:http://internal.amazon.com/coral/com.amazon.bedrock.validation/",
						"x-amzn-requestid": "11111111-2222-3333-4444-555555555555",
					},
					chunks: [Buffer.from(JSON.stringify({ message: "Too many strict tools (21 > 20)" }))],
				},
				{ chunks: toolFrames },
			],
		});

		scenarios.error_status = await run({
			model: claude,
			context: hello,
			options: { cacheRetention: "none", env: SIGNING_ENV },
			responses: [
				{
					status: 403,
					headers: {
						"content-type": "application/json",
						"x-amzn-errortype": "AccessDeniedException:http://internal.amazon.com/coral/com.amazon.bedrock/",
						"x-amzn-requestid": "99999999-2222-3333-4444-555555555555",
					},
					chunks: [Buffer.from(JSON.stringify({ message: "The security token included in the request is invalid." }))],
				},
			],
		});

		// A gateway that answers with headers outside Bedrock's modeled set: `onResponse` is what
		// exposes them, and the adapter captures the raw Smithy response to do it.
		scenarios.response_headers = await run({
			model: claude,
			context: hello,
			options: { cacheRetention: "none", env: SIGNING_ENV },
			responses: [
				{
					headers: {
						"content-type": "application/vnd.amazon.eventstream",
						"x-amzn-requestid": "req-123",
						"x-bifrost-provider": "bedrock",
					},
					chunks: textFrames,
				},
			],
			hooks: { response: true, payload: true },
		});

		scenarios.simple_reasoning = await run({
			model: claude,
			context: helloWithSystem,
			simple: true,
			options: { reasoning: "high", env: SIGNING_ENV, maxTokens: 2000 },
			responses: [{ chunks: thinkingFrames }],
		});

		scenarios.payload_capture = await run({
			model: nova,
			context: {
				systemPrompt: "You are helpful.",
				messages: [{ role: "user", content: [{ type: "text", text: "   " }], timestamp: 1700000000000 }],
			},
			options: { cacheRetention: "short", env: SIGNING_ENV },
			responses: [{ chunks: textFrames }],
			hooks: { payload: true },
			abort: "before",
		});

		return { fixedNow: FIXED_NOW, scenarios };
	} finally {
		globalThis.Date = realDate;
		Date.now = realNow;
		globalThis.crypto.randomUUID = realRandomUUID;
		Object.defineProperty(performance, "now", { value: realPerformanceNow, configurable: true, writable: true });
		unlinkSync(stubPath);
	}
}
