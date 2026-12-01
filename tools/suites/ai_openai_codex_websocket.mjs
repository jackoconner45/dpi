// Golden values for the Codex adapter's WebSocket transport (api/openai-codex-responses.ts).
//
// The adapter reads `globalThis.WebSocket`, which is exactly how its own transport is testable: this
// suite installs a scripted class in that slot and records the handshake URL, the handshake headers,
// every frame the adapter sent, and every close it asked for. Everything else it records the same way
// `ai_openai_codex_responses` does: the SSE requests a fallback produces, the delays the retry policy
// asked for, every pushed event, the terminal message, and the session's debug counters.
//
// What a scripted socket cannot show is real TLS and a real `chatgpt.com`; there is no network here at
// all, and the recorded decisions - which transport ran, whether it was retried, whether the session
// is marked as fallen back - are the contract instead.
//
// Scripted socket steps, per frame the adapter sends:
//   { json: {...} }        a text frame holding that JSON
//   { binary: {...} }      the same as a Uint8Array, which the adapter decodes as UTF-8
//   { error: "message" }   an `error` event
//   { close: {…} }         a `close` event, with its code and reason
// `{ open: false }` never opens, so the adapter's connect timeout is what fails the socket.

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

function accessToken(accountId) {
	const encode = (value) => Buffer.from(JSON.stringify(value)).toString("base64");
	const payload = { "https://api.openai.com/auth": { chatgpt_account_id: accountId } };
	return `${encode({ alg: "none", typ: "JWT" })}.${encode(payload)}.signature`;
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

/// Installs a scripted `WebSocket` and returns the harness that records what the adapter did.
function scriptedWebSockets(scripts) {
	const sockets = [];
	const real = globalThis.WebSocket;
	let index = 0;
	class FakeWebSocket {
		constructor(url, options) {
			this.script = scripts[Math.min(index, scripts.length - 1)] ?? {};
			index += 1;
			this.listeners = { open: [], message: [], error: [], close: [] };
			this.readyState = 0;
			this.frameCount = 0;
			this.record = {
				url: String(url),
				headers: options?.headers ?? {},
				frames: [],
				closes: [],
				opened: false,
				// The script the socket was driven with, as the exact frames it answers with: the port is
				// driven by the same text, so a re-serialised object cannot reorder a field.
				script: {
					opens: this.script.open !== false,
					replies: (this.script.replies ?? [this.script.reply ?? []]).map((reply) =>
						reply.map((step) => {
							if (step.close) {
								return { close: { code: step.close.code, reason: step.close.reason ?? "" } };
							}
							if (step.error) return { error: step.error };
							if (step.binary) return { binary: JSON.stringify(step.binary) };
							return { text: JSON.stringify(step.json ?? step) };
						}),
					),
				},
			};
			sockets.push(this.record);
			queueMicrotask(() => {
				if (this.script.open === false) return;
				this.record.opened = true;
				this.readyState = 1;
				this.emit("open", {});
			});
		}

		addEventListener(type, listener) {
			(this.listeners[type] ??= []).push(listener);
		}

		removeEventListener(type, listener) {
			this.listeners[type] = (this.listeners[type] ?? []).filter((one) => one !== listener);
		}

		emit(type, event) {
			for (const listener of this.listeners[type] ?? []) listener(event);
		}

		send(data) {
			this.record.frames.push(typeof data === "string" ? data : Buffer.from(data).toString("utf8"));
			// A reply per frame the socket receives: the last one repeats, so a single-frame script can
			// be written as `reply: [...]`. A retry on the same socket needs `replies: [[...], [...]]`.
			const replies = this.script.replies ?? [this.script.reply ?? []];
			const reply = replies[Math.min(this.frameCount, replies.length - 1)];
			this.frameCount = (this.frameCount ?? 0) + 1;
			queueMicrotask(() => {
				for (const step of reply) {
					if (this.readyState === 3) return;
					if (step.close) {
						this.readyState = 3;
						this.record.serverClosed = true;
						this.emit("close", {
							code: step.close.code,
							reason: step.close.reason ?? "",
							wasClean: step.close.wasClean ?? false,
						});
						continue;
					}
					if (step.error) {
						this.emit("error", { message: step.error });
						continue;
					}
					if (step.binary) {
						this.emit("message", { data: new TextEncoder().encode(JSON.stringify(step.binary)) });
						continue;
					}
					this.emit("message", { data: JSON.stringify(step.json ?? step) });
				}
			});
		}

		close(code, reason) {
			this.record.closes.push({ code, reason });
			if (this.readyState === 3) return;
			this.readyState = 3;
			queueMicrotask(() => this.emit("close", { code, reason, wasClean: code === 1000 }));
		}
	}
	globalThis.WebSocket = FakeWebSocket;
	return {
		sockets,
		restore() {
			globalThis.WebSocket = real;
		},
	};
}

/// A scripted `fetch`, for the SSE answers a fallback produces. Records every request.
function scriptedFetch(responses) {
	const calls = [];
	let call = 0;
	const encoder = new TextEncoder();
	const fetch = async (url, init) => {
		const headerEntries =
			init.headers instanceof Headers ? [...init.headers.entries()] : Object.entries(init.headers ?? {});
		const scripted = responses[Math.min(call, responses.length - 1)];
		call += 1;
		calls.push({
			url: String(url),
			method: init.method,
			headers: Object.fromEntries(headerEntries),
			headerNames: headerEntries.map(([name]) => name),
			bodyText: typeof init.body === "string" ? init.body : null,
			compressed: init.body instanceof Uint8Array,
			responseHeaders: Object.fromEntries(new Headers(scripted.headers ?? {}).entries()),
			responseChunks: (scripted.chunks ?? []).map((chunk) =>
				Buffer.from(typeof chunk === "string" ? new TextEncoder().encode(chunk) : chunk).toString(
					"base64",
				),
			),
		});
		const chunks = (scripted.chunks ?? []).map((chunk) =>
			typeof chunk === "string" ? encoder.encode(chunk) : chunk,
		);
		let index = 0;
		const status = scripted.status ?? 200;
		return {
			ok: status >= 200 && status < 300,
			status,
			statusText: scripted.statusText ?? "OK",
			headers: new Headers(scripted.headers ?? {}),
			text: async () => new TextDecoder().decode(Buffer.concat(chunks)),
			body: {
				getReader() {
					return {
						async read() {
							if (index >= chunks.length) return { done: true, value: undefined };
							return { done: false, value: chunks[index++] };
						},
						releaseLock() {},
						async cancel() {},
					};
				},
			},
		};
	};
	return { fetch, calls };
}

export async function generate() {
	const { stream, getOpenAICodexWebSocketDebugStats, resetOpenAICodexWebSocketDebugStats, closeOpenAICodexWebSocketSessions } =
		await import(`${SOURCE}/api/openai-codex-responses.ts`);
	const { normalizeContext } = await import(`${SOURCE}/utils/transcript.ts`);

	const realNow = Date.now;
	const realPerformanceNow = performance.now;
	const realSetTimeout = globalThis.setTimeout;
	Date.now = () => FIXED_NOW;
	Object.defineProperty(performance, "now", { value: () => 0, configurable: true, writable: true });

	try {
		const token = accessToken("acct_ws");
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
		const otherModel = { ...model, id: "gpt-5.1-codex-mini" };

		const completed = (id) => ({ type: "response.done", response: { id, status: "completed", end_turn: true } });
		const textReply = (id, text) => [
			{ type: "response.created", response: { id, status: "in_progress" } },
			{ type: "response.output_item.added", output_index: 0, item: { type: "message", id: `msg_${id}`, role: "assistant", content: [] } },
			{ type: "response.output_text.delta", output_index: 0, delta: text },
			{
				type: "response.output_item.done",
				output_index: 0,
				item: {
					type: "message",
					id: `msg_${id}`,
					role: "assistant",
					status: "completed",
					content: [{ type: "output_text", text, annotations: [] }],
				},
			},
			completed(id),
		];
		const sseCompleted = (id) => [
			`data: ${JSON.stringify({ type: "response.completed", response: { id, status: "completed" } })}\n\n`,
		];

		/// One turn: installs nothing, records the events and the terminal message.
		const turn = async ({ context, options, fetch, delayLog, recorded, turnModel }) => {
			const observed = [];
			const delays = delayLog;
			globalThis.setTimeout = (fn, ms, ...args) => {
				delays.push(ms);
				return realSetTimeout(fn, ms, ...args);
			};
			try {
				const eventStream = stream(modelFor(options), normalizeContext(context), { apiKey: token, fetch, ...options });
				for await (const event of eventStream) observed.push(JSON.parse(JSON.stringify(event)));
				const result = await eventStream.result();
				return {
					// Everything the port needs to replay this turn: the model, the options and the context
					// the original was driven with. They are inputs, recorded so the port cannot be handed a
					// context the original never saw.
					model: JSON.parse(JSON.stringify(turnModel)),
					options: JSON.parse(JSON.stringify(recorded)),
					context: JSON.parse(JSON.stringify(context)),
					events: stripStacks(observed),
					eventTypes: observed.map((event) => event.type),
					result: stripStacks(JSON.parse(JSON.stringify(result))),
				};
			} finally {
				globalThis.setTimeout = realSetTimeout;
			}
		};

		// A scenario names the model per turn; the default is the module-level one.
		let modelFor = () => model;

		/// Runs one scenario: fresh session state, fresh sockets, and the recorded outcome.
		const scenario = async ({ scripts, calls, responses = [{ chunks: sseCompleted("resp_sse") }] }) => {
			resetOpenAICodexWebSocketDebugStats();
			closeOpenAICodexWebSocketSessions();
			const websockets = scriptedWebSockets(scripts);
			const responder = scriptedFetch(responses);
			const delays = [];
			const turns = [];
			let context = { messages: [{ role: "user", content: "Hello", timestamp: 1700000000000 }] };
			let previousResult = null;
			try {
				for (const [index, call] of calls.entries()) {
					modelFor = call.model ? () => call.model : () => model;
					if (index > 0) {
						// Each later turn replays the previous reply, then the caller's new message when it has
						// one - which is what makes the second request a continuation of the first.
						context = {
							messages: [
								...context.messages,
								JSON.parse(JSON.stringify(previousResult)),
								...(call.append ? [call.append] : []),
							],
						};
					}
					const outcome = await turn({
						context,
						options: call.options ?? {},
						fetch: responder.fetch,
						delayLog: delays,
						recorded: call.options ?? {},
						turnModel: modelFor(),
					});
					turns.push(outcome);
					previousResult = outcome.result;
				}
			} finally {
				websockets.restore();
				modelFor = () => model;
			}
			const sessionId = calls[0]?.options?.sessionId;
			return {
				turns,
				sseRequests: responder.calls,
				// Snapshot: a later scenario closes the sockets this one left cached, and the record is the
				// live array the adapter mutates.
				sockets: JSON.parse(JSON.stringify(websockets.sockets)),
				// Every `setTimeout` the adapter scheduled, including its socket timers (the connect timeout,
				// the idle-cache expiry, the per-frame idle timeout). Retry sleeps appear here too.
				timers: delays,
				stats: sessionId ? (getOpenAICodexWebSocketDebugStats(sessionId) ?? null) : null,
			};
		};

		const scenarios = {};

		// The socket path: the handshake headers carry the socket beta value, and the first frame is the
		// whole request body with `type: "response.create"` in front.
		scenarios.websocket_request = await scenario({
			scripts: [{ reply: textReply("resp_ws", "Hi") }],
			calls: [{ options: { sessionId: "sess-ws" } }],
		});

		// A reply delivered as binary frames is decoded the same way.
		scenarios.websocket_binary_frame = await scenario({
			scripts: [{ reply: textReply("resp_bin", "Bin").map((json) => ({ binary: json })) }],
			calls: [{ options: { sessionId: "sess-bin" } }],
		});

		// Two turns in one session: the socket is reused, and the second request sends only the delta
		// with `previous_response_id`.
		scenarios.websocket_continuation = await scenario({
			scripts: [
				{ reply: textReply("resp_1", "First") },
				{ reply: textReply("resp_2", "Second") },
			],
			calls: [
				{ options: { sessionId: "sess-cont", transport: "auto" } },
				{
					options: { sessionId: "sess-cont", transport: "auto" },
					append: { role: "user", content: "Again", timestamp: 1700000000003 },
				},
			],
		});

		// A transcript that is not a continuation of the previous one sends the whole context again.
		scenarios.websocket_continuation_mismatch = await scenario({
			scripts: [
				{ reply: textReply("resp_m1", "First") },
				{ reply: textReply("resp_m2", "Second") },
			],
			calls: [
				{ options: { sessionId: "sess-mismatch", transport: "auto" } },
				{
					model: otherModel,
					options: { sessionId: "sess-mismatch", transport: "auto" },
					append: { role: "user", content: "Again", timestamp: 1700000000003 },
				},
			],
		});

		// No `transport` option: the socket runs, but `useCachedContext` compares the *raw* option, so an
		// absent one never sends a delta - only an explicit `"auto"` or `"websocket-cached"` does.
		scenarios.websocket_no_transport_option = await scenario({
			scripts: [{ replies: [textReply("resp_d1", "First"), textReply("resp_d2", "Second")] }],
			calls: [
				{ options: { sessionId: "sess-default" } },
				{
					options: { sessionId: "sess-default" },
					append: { role: "user", content: "Again", timestamp: 1700000000003 },
				},
			],
		});

		// `transport: "websocket-cached"` uses the cached context as well.
		scenarios.websocket_cached_transport = await scenario({
			scripts: [{ replies: [textReply("resp_c1", "First"), textReply("resp_c2", "Second")] }],
			calls: [
				{ options: { sessionId: "sess-cached", transport: "websocket-cached" } },
				{
					options: { sessionId: "sess-cached", transport: "websocket-cached" },
					append: { role: "user", content: "Again", timestamp: 1700000000003 },
				},
			],
		});

		// `transport: "websocket"` never uses the cached context, so both turns send everything.
		scenarios.websocket_transport_plain = await scenario({
			scripts: [
				{ reply: textReply("resp_p1", "First") },
				{ reply: textReply("resp_p2", "Second") },
			],
			calls: [
				{ options: { sessionId: "sess-plain", transport: "websocket" } },
				{
					options: { sessionId: "sess-plain", transport: "websocket" },
					append: { role: "user", content: "Again", timestamp: 1700000000003 },
				},
			],
		});

		// An `error` frame is the API's refusal, not a transport failure: no SSE fallback follows.
		scenarios.websocket_error_event = await scenario({
			scripts: [{ reply: [{ type: "error", code: "server_error", message: "ws boom" }] }],
			calls: [{ options: { sessionId: "sess-err" } }],
		});

		// A socket that closes before the message starts falls back to SSE, and the session is marked.
		scenarios.websocket_close_before_start = await scenario({
			scripts: [{ reply: [{ close: { code: 1006 } }] }],
			calls: [{ options: { sessionId: "sess-close" } }],
		});

		// The session mark makes the next request skip the socket entirely: no second socket is opened.
		scenarios.websocket_fallback_remembers = await scenario({
			scripts: [{ reply: [{ close: { code: 1006 } }] }],
			calls: [
				{ options: { sessionId: "sess-remember" } },
				{ options: { sessionId: "sess-remember" } },
			],
		});

		// A close after the first event is a failed turn, not a fallback: the message had started.
		scenarios.websocket_close_after_start = await scenario({
			scripts: [
				{
					reply: [
						{ type: "response.created", response: { id: "resp_half", status: "in_progress" } },
						{ type: "response.output_item.added", output_index: 0, item: { type: "message", id: "msg_half", role: "assistant", content: [] } },
						{ type: "response.output_text.delta", output_index: 0, delta: "half" },
						{ close: { code: 1006 } },
					],
				},
			],
			calls: [{ options: { sessionId: "sess-half" } }],
		});

		// The server's connection-limit refusal is retried once on a fresh socket.
		scenarios.websocket_connection_limit = await scenario({
			scripts: [
				{ reply: [{ type: "error", code: "websocket_connection_limit_reached", message: "too many" }] },
				{ reply: textReply("resp_limit", "After retry") },
			],
			calls: [{ options: { sessionId: "sess-limit" } }],
		});

		// A forgotten continuation is retried once with the whole context.
		scenarios.websocket_previous_response_not_found = await scenario({
			scripts: [
				{
					replies: [
						textReply("resp_found1", "First"),
						[{ type: "error", code: "previous_response_not_found", message: "gone" }],
						textReply("resp_found2", "Second"),
					],
				},
			],
			calls: [
				{ options: { sessionId: "sess-found", transport: "auto" } },
				{
					options: { sessionId: "sess-found", transport: "auto" },
					append: { role: "user", content: "Again", timestamp: 1700000000003 },
				},
			],
		});

		// A socket that never opens fails on the connect timeout, which the caller can shorten.
		scenarios.websocket_connect_timeout = await scenario({
			scripts: [{ open: false }],
			calls: [{ options: { sessionId: "sess-timeout", websocketConnectTimeoutMs: 5 } }],
		});

		// A close with "message too big" gets its reason text, and falls back like any close.
		scenarios.websocket_message_too_big = await scenario({
			scripts: [{ reply: [{ close: { code: 1009 } }] }],
			calls: [{ options: { sessionId: "sess-big" } }],
		});

		// A socket that opens and never answers fails on the idle timeout, which is `timeoutMs`.
		scenarios.websocket_idle_timeout = await scenario({
			scripts: [{ reply: [] }],
			calls: [{ options: { sessionId: "sess-idle", timeoutMs: 5 } }],
		});

		// `transport: "sse"` never opens a socket, even though one is available.
		scenarios.websocket_not_used_for_sse = await scenario({
			scripts: [{ reply: textReply("resp_unused", "unused") }],
			calls: [{ options: { sessionId: "sess-sse", transport: "sse" } }],
		});

		return {
			fixedNow: FIXED_NOW,
			token,
			model,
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
