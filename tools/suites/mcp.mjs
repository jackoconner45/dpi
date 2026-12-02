// Golden values for the MCP client, its transports, and every pure helper.
//
// The client cases run the real `McpClient` over the package's own in-memory transport, with a
// scripted server on the other end, and record what the client actually puts on the wire: the
// JSON-RPC envelopes in order, each step's result or error, notification dispatch, and how many
// times the close listener fired. Nothing here is written by hand from a reading of the
// implementation.
//
// The server script is declarative on purpose: each method maps to an ordered list of answers
// (`{ result }`, `{ error }`, `{ pending: true }`, optionally with `emit` notifications sent first),
// and the last answer repeats. Each case records its own options, script and steps, so the fixture
// carries the whole experiment and the port's oracle test replays it without a second copy of the
// scenario. The two sides cannot drift.
//
// Usage: node tools/gen-golden.mjs mcp crates/dpi-mcp/tests/fixtures/mcp.json

import {
	McpClient,
	createMcpResultSchema,
	createMcpToolName,
	limitMcpContent,
	mcpNamespace,
	mcpServerSummary,
	MCP_OUTPUT_MAX_BYTES,
	normalizeMcpInputSchema,
	toLlmContent,
	toMcpModelContent,
	validateMcpServerConfig,
	isMcpServerOverride,
} from "/home/malachi/pi/packages/mcp/src/index.ts";
import { createInMemoryTransportPair } from "/home/malachi/pi/packages/mcp/src/testing/index.ts";

/** Notification methods every case listens on, so dispatch is observed rather than assumed. */
const LISTENED_METHODS = [
	"notifications/tools/list_changed",
	"notifications/resources/list_changed",
	"notifications/progress",
	"notifications/cancelled",
	"notifications/message",
];

/** Let every queued microtask (and the scripted server's replies) run. */
const settle = async (rounds = 40) => {
	for (let i = 0; i < rounds; i++) await new Promise((resolve) => setTimeout(resolve, 0));
};

/**
 * A scripted server. `script` maps a method to an ordered list of answers; the last one repeats.
 * An answer is `{ result }`, `{ error: { code, message, data } }` or `{ pending: true }`, and may
 * carry `emit: [{ method, params }]` notifications that are sent before it answers.
 */
async function startServer(script) {
	const pair = createInMemoryTransportPair();
	const messages = [];
	// The wire text as the server received it. `JSON.stringify` of a parsed object writes the keys in
	// the order they arrived, so this is the byte sequence the port must produce - the only way an
	// oracle comparing parsed values can catch a serializer that sorts object keys.
	const lines = [];
	const cursors = new Map();
	pair.server.onMessage((message) => {
		lines.push(JSON.stringify(message));
		messages.push(JSON.parse(JSON.stringify(message)));
		if (!("id" in message) || !("method" in message)) return;
		const answers = script[message.method];
		queueMicrotask(async () => {
			if (answers === undefined) return;
			const index = cursors.get(message.method) ?? 0;
			cursors.set(message.method, index + 1);
			const answer = answers[Math.min(index, answers.length - 1)];
			for (const emission of answer.emit ?? []) {
				await pair.server.send({
					jsonrpc: "2.0",
					method: emission.method,
					...(emission.params === undefined ? {} : { params: emission.params }),
				});
			}
			if (answer.pending) return;
			if (answer.error) {
				await pair.server.send({
					jsonrpc: "2.0",
					id: message.id,
					error: {
						code: answer.error.code,
						message: answer.error.message,
						...(answer.error.data === undefined ? {} : { data: answer.error.data }),
					},
				});
				return;
			}
			await pair.server.send({
				jsonrpc: "2.0",
				id: message.id,
				result: typeof answer.result === "function" ? answer.result(message) : answer.result,
			});
		});
	});
	// The server end must be started before the client sends its first request.
	await pair.server.start();
	return { pair, messages, lines };
}

/** An error as the fixture records it: the JavaScript class name, message, and JSON-RPC code. */
function errorOf(error) {
	return {
		name: error?.name ?? "Error",
		message: error?.message ?? String(error),
		...(typeof error?.code === "number" ? { code: error.code } : {}),
		...(error?.data === undefined ? {} : { data: error.data }),
	};
}

/**
 * One client case: build the client from `options`, attach every listener, optionally register the
 * case's own request handlers, run `steps` against the scripted server, and record everything
 * observable.
 */
async function runClientCase({ name, options = {}, script, steps, handlers = [] }) {
	// A step's or handler's params and results reach the wire, where field order is visible. JSON
	// files preserve that order, but a reader that sorts objects loses it, so the text is recorded
	// next to the value and a replay parses the text.
	steps = steps.map((step) => ({
		...step,
		...(step.params === undefined ? {} : { paramsText: JSON.stringify(step.params) }),
	}));
	handlers = handlers.map((handler) => ({
		...handler,
		...(handler.result === undefined ? {} : { resultText: JSON.stringify(handler.result) }),
	}));
	const { pair, messages, lines } = await startServer(script);
	const outcomes = [];
	const notifications = Object.fromEntries(LISTENED_METHODS.map((method) => [method, []]));
	const errors = [];
	const progress = [];
	const handlerCalls = [];
	let closeCount = 0;
	let observedCloseCount = null;
	const client = new McpClient({ name: "oracle-client", version: "1.0.0", ...options });
	for (const method of LISTENED_METHODS) {
		client.onNotification(method, (params) => notifications[method].push(params ?? null));
	}
	client.onError((error) => errors.push(errorOf(error)));
	client.onClose(() => {
		closeCount++;
	});
	for (const handler of handlers) {
		// A handler a caller registers herself; `slow` waits until the server cancels it.
		client.setRequestHandler(handler.method, async (params, context) => {
			handlerCalls.push({ method: handler.method, params: params ?? null });
			if (handler.aborted) {
				await new Promise((_resolve, reject) => {
					context.signal.addEventListener("abort", () => reject(new Error(`aborted: ${context.signal.reason}`)), {
						once: true,
					});
				});
			}
			if (handler.error) throw new Error(handler.error.message);
			return handler.result;
		});
	}

	for (const step of steps) {
		try {
			switch (step.kind) {
				case "connect": {
					const result = await client.connect(pair.client);
					outcomes.push({
						step: "connect",
						result: {
							protocolVersion: result.protocolVersion,
							capabilities: result.capabilities,
							serverInfo: result.serverInfo,
							...(result.instructions === undefined ? {} : { instructions: result.instructions }),
						},
						state: client.connectionState,
						reportedProtocolVersion: client.protocolVersion ?? null,
						reportedServerInfo: client.serverInfo ?? null,
						reportedCapabilities: client.serverCapabilities ?? null,
						reportedInstructions: client.instructions ?? null,
					});
					break;
				}
				case "listTools":
					outcomes.push({ step: "listTools", result: await client.listTools() });
					break;
				case "listResources":
					outcomes.push({ step: "listResources", result: await client.listResources() });
					break;
				case "listResourceTemplates":
					outcomes.push({ step: "listResourceTemplates", result: await client.listResourceTemplates() });
					break;
				case "listResourcesPage":
					outcomes.push({ step: "listResourcesPage", result: await client.listResourcesPage(step.cursor) });
					break;
				case "listResourceTemplatesPage":
					outcomes.push({
						step: "listResourceTemplatesPage",
						result: await client.listResourceTemplatesPage(step.cursor),
					});
					break;
				case "readResource":
					outcomes.push({ step: "readResource", result: await client.readResource(step.uri) });
					break;
				case "callTool":
					outcomes.push({ step: "callTool", result: await client.callTool(step.tool, step.arguments) });
					break;
				case "callToolWithProgress":
					outcomes.push({
						step: "callToolWithProgress",
						...asOutcome(
							await client
								.callTool(step.tool, {}, { timeoutMs: step.timeoutMs, onProgress: (entry) => progress.push(entry) })
								.then(
									(value) => ({ value }),
									(error) => ({ error: errorOf(error) }),
								),
						),
					});
					break;
				case "ping":
					await client.ping();
					outcomes.push({ step: "ping", result: null });
					break;
				case "notify":
					await client.notify(step.method, step.params);
					outcomes.push({ step: "notify", result: null });
					break;
				case "request":
					outcomes.push({
						step: "request",
						...asOutcome(
							await client
								.request(step.method, step.params, {
									onProgress: step.onProgress ? (entry) => progress.push(entry) : undefined,
								})
								.then(
									(value) => ({ value }),
									(error) => ({ error: errorOf(error) }),
								),
						),
					});
					break;
				case "abort": {
					const controller = new AbortController();
					const call = client
						.request(step.method, step.params, { signal: controller.signal, timeoutMs: step.timeoutMs })
						.then(
							(value) => ({ value }),
							(error) => ({ error: errorOf(error) }),
						);
					await settle(2);
					controller.abort(step.reason ?? "stop");
					outcomes.push({ step: "abort", ...(await call) });
					break;
				}
				case "timeout":
					outcomes.push({
						step: "timeout",
						...asOutcome(
							await client.request(step.method, step.params, { timeoutMs: step.timeoutMs }).then(
								(value) => ({ value }),
								(error) => ({ error: errorOf(error) }),
							),
						),
					});
					break;
				case "close":
					await client.close();
					outcomes.push({ step: "close", state: client.connectionState });
					break;
				case "observeCloseCount":
					observedCloseCount = closeCount;
					outcomes.push({ step: "observeCloseCount", count: closeCount });
					break;
				case "serverRequest":
					await pair.server.send({ jsonrpc: "2.0", id: step.id, method: step.method, params: step.params });
					await settle();
					outcomes.push({ step: "serverRequest", result: null });
					break;
				case "serverNotify":
					await pair.server.send({
						jsonrpc: "2.0",
						method: step.method,
						...(step.params === undefined ? {} : { params: step.params }),
					});
					await settle();
					outcomes.push({ step: "serverNotify", result: null });
					break;
				case "serverResponse":
					await pair.server.send({ jsonrpc: "2.0", id: step.id, result: step.result });
					await settle();
					outcomes.push({ step: "serverResponse", result: null });
					break;
				case "serverClose":
					await pair.server.close();
					await settle();
					outcomes.push({ step: "serverClose", state: client.connectionState });
					break;
				default:
					throw new Error(`unknown step ${step.kind}`);
			}
		} catch (error) {
			outcomes.push({ step: step.kind, error: errorOf(error) });
		}
	}

	await settle();
	if (observedCloseCount === null) observedCloseCount = closeCount;
	await client.close().catch(() => {});
	await settle();
	return {
		name,
		options,
		script,
		steps,
		handlers,
		outcomes,
		messages,
		lines,
		notifications,
		errors,
		progress,
		handlerCalls,
		closeCount: observedCloseCount,
		finalCloseCount: closeCount,
		finalState: client.connectionState,
	};
}

/** `{ value }` becomes `{ result }`, so a fixture step reads the same either way. */
function asOutcome(outcome) {
	return "value" in outcome ? { result: outcome.value } : outcome;
}

const INITIALIZE = {
	result: {
		protocolVersion: "2025-11-25",
		capabilities: { tools: { listChanged: true } },
		serverInfo: { name: "oracle-server", version: "9.9.9" },
		instructions: "Use the test tools.",
	},
};

const SEARCH = { name: "search", description: "Search", inputSchema: { type: "object" } };
const READ = {
	name: "read",
	inputSchema: { type: "object" },
	outputSchema: { type: "object" },
	annotations: { readOnlyHint: true },
};

/** The client cases: one per behaviour the client owns. */
async function clientCases() {
	return [
		await runClientCase({
			name: "handshake",
			script: { initialize: [INITIALIZE] },
			steps: [{ kind: "connect" }, { kind: "observeCloseCount" }, { kind: "close" }],
		}),

		await runClientCase({
			name: "handshake-with-roots-title-and-capabilities",
			options: {
				title: "Oracle",
				roots: [{ uri: "file:///workspace", name: "workspace" }, { uri: "file:///b" }],
				capabilities: { sampling: {} },
			},
			script: { initialize: [INITIALIZE] },
			steps: [
				{ kind: "connect" },
				{ kind: "serverRequest", id: "roots-1", method: "roots/list" },
				{ kind: "serverRequest", id: "ping-1", method: "ping" },
				{ kind: "close" },
			],
		}),

		await runClientCase({
			name: "empty-roots-still-declare-the-capability",
			options: { roots: [] },
			script: { initialize: [INITIALIZE] },
			steps: [{ kind: "connect" }, { kind: "serverRequest", id: "roots-2", method: "roots/list" }],
		}),

		await runClientCase({
			name: "older-protocol-version",
			script: {
				initialize: [
					{
						result: {
							protocolVersion: "2024-11-05",
							capabilities: {},
							serverInfo: { name: "old-server", version: "0.1.0" },
						},
					},
				],
			},
			steps: [{ kind: "connect" }],
		}),

		await runClientCase({
			name: "unsupported-protocol-version",
			script: {
				initialize: [
					{
						result: {
							protocolVersion: "1999-01-01",
							capabilities: {},
							serverInfo: { name: "ancient", version: "1" },
						},
					},
				],
			},
			steps: [{ kind: "connect" }],
		}),

		await runClientCase({
			name: "invalid-initialize-result",
			script: { initialize: [{ result: { capabilities: {}, serverInfo: { name: "x" } } }] },
			steps: [{ kind: "connect" }],
		}),

		await runClientCase({
			name: "initialize-error",
			script: { initialize: [{ error: { code: -32602, message: "unsupported client", data: { why: "test" } } }] },
			steps: [{ kind: "connect" }],
		}),

		await runClientCase({
			name: "list-tools-pagination",
			script: {
				initialize: [INITIALIZE],
				"tools/list": [
					{ result: { tools: [SEARCH], nextCursor: "page-2" } },
					{ result: { tools: [READ], nextCursor: "" } },
				],
			},
			steps: [{ kind: "connect" }, { kind: "listTools" }],
		}),

		await runClientCase({
			name: "list-tools-null-cursor",
			script: {
				initialize: [INITIALIZE],
				"tools/list": [{ result: { tools: [SEARCH, READ], nextCursor: null } }],
			},
			steps: [{ kind: "connect" }, { kind: "listTools" }],
		}),

		await runClientCase({
			name: "list-tools-duplicate-cursor",
			script: { initialize: [INITIALIZE], "tools/list": [{ result: { tools: [], nextCursor: "same" } }] },
			steps: [{ kind: "connect" }, { kind: "listTools" }],
		}),

		await runClientCase({
			name: "list-tools-invalid-entry",
			script: { initialize: [INITIALIZE], "tools/list": [{ result: { tools: [{ name: "no-schema" }] } }] },
			steps: [{ kind: "connect" }, { kind: "listTools" }],
		}),

		await runClientCase({
			name: "list-tools-invalid-result",
			script: { initialize: [INITIALIZE], "tools/list": [{ result: { notTools: [] } }] },
			steps: [{ kind: "connect" }, { kind: "listTools" }],
		}),

		await runClientCase({
			name: "resources",
			script: {
				initialize: [INITIALIZE],
				"resources/list": [
					{ result: { resources: [{ uri: "file:///a", name: "a", mimeType: "text/plain" }], nextCursor: "2" } },
					{ result: { resources: [{ uri: "file:///b" }] } },
				],
				"resources/templates/list": [
					{ result: { resourceTemplates: [{ uriTemplate: "repo://{owner}/{repo}", name: "repo" }] } },
				],
				"resources/read": [
					{ result: { contents: [{ uri: "file:///a", text: "hello", mimeType: "text/plain" }] } },
				],
			},
			steps: [
				{ kind: "connect" },
				{ kind: "listResources" },
				{ kind: "listResourcesPage" },
				{ kind: "listResourcesPage", cursor: "2" },
				{ kind: "listResourceTemplates" },
				{ kind: "listResourceTemplatesPage" },
				{ kind: "readResource", uri: "file:///a" },
			],
		}),

		await runClientCase({
			name: "read-resource-invalid",
			script: { initialize: [INITIALIZE], "resources/read": [{ result: { contents: [{ uri: "file:///a" }] } }] },
			steps: [{ kind: "connect" }, { kind: "readResource", uri: "file:///a" }],
		}),

		await runClientCase({
			name: "call-tool",
			script: {
				initialize: [INITIALIZE],
				"tools/call": [
					{ result: { content: [{ type: "text", text: "ok" }], structuredContent: { count: 3 } } },
					{ error: { code: 1234, message: "tool failed", data: { retryable: false } } },
					// Servers that only return structured content omit `content`.
					{ result: { structuredContent: { ok: true } } },
					// MCP 2026-07-28 allows any JSON value as structured content.
					{ result: { content: [], structuredContent: [1, 2] } },
					{ result: { content: [], structuredContent: null } },
					{ result: { content: [], structuredContent: "text" } },
					{ result: { content: [], structuredContent: 3 } },
					{ result: { content: [], structuredContent: false } },
				],
			},
			steps: [
				{ kind: "connect" },
				{ kind: "callTool", tool: "count", arguments: { count: 3 } },
				{ kind: "callTool", tool: "fail" },
				{ kind: "callTool", tool: "structured", arguments: {} },
				{ kind: "callTool", tool: "any" },
				{ kind: "callTool", tool: "null" },
				{ kind: "callTool", tool: "string" },
				{ kind: "callTool", tool: "number" },
				{ kind: "callTool", tool: "false" },
			],
		}),

		await runClientCase({
			name: "call-tool-invalid-content",
			script: { initialize: [INITIALIZE], "tools/call": [{ result: { content: "not a list" } }] },
			steps: [{ kind: "connect" }, { kind: "callTool", tool: "broken" }],
		}),

		await runClientCase({
			name: "call-tool-arguments-absent-or-empty",
			script: {
				initialize: [INITIALIZE],
				"tools/call": [{ result: { content: [{ type: "text", text: "ok" }] } }],
			},
			steps: [
				{ kind: "connect" },
				{ kind: "callTool", tool: "no-args" },
				{ kind: "callTool", tool: "empty-args", arguments: {} },
			],
		}),

		await runClientCase({
			name: "jsonrpc-error-without-data",
			script: { initialize: [INITIALIZE], "tools/call": [{ error: { code: -32602, message: "bad params" } }] },
			steps: [{ kind: "connect" }, { kind: "callTool", tool: "x" }],
		}),

		await runClientCase({
			name: "ping-and-notify",
			script: { initialize: [INITIALIZE], ping: [{ result: {} }] },
			steps: [
				{ kind: "connect" },
				{ kind: "ping" },
				{ kind: "notify", method: "notifications/tools/list_changed" },
				{ kind: "notify", method: "notifications/progress", params: { progressToken: 99, progress: 1 } },
			],
		}),

		await runClientCase({
			name: "abort-sends-cancellation",
			script: { initialize: [INITIALIZE], "tools/call": [{ pending: true }] },
			steps: [
				{ kind: "connect" },
				{ kind: "abort", method: "tools/call", params: { name: "wait" }, reason: "stop" },
			],
		}),

		await runClientCase({
			name: "abort-without-reason-omits-the-field",
			script: { initialize: [INITIALIZE], "tools/call": [{ pending: true }] },
			steps: [{ kind: "connect" }, { kind: "abort", method: "tools/call", params: { name: "wait" } }],
		}),

		await runClientCase({
			name: "timeout-sends-cancellation",
			script: { initialize: [INITIALIZE], "tools/call": [{ pending: true }] },
			steps: [
				{ kind: "connect" },
				{ kind: "timeout", method: "tools/call", params: { name: "wait" }, timeoutMs: 20 },
			],
		}),

		await runClientCase({
			name: "timed-out-initialize-is-not-cancelled",
			options: { requestTimeoutMs: 20 },
			script: { initialize: [{ pending: true }] },
			steps: [{ kind: "connect" }],
		}),

		await runClientCase({
			name: "connect-twice",
			script: { initialize: [INITIALIZE] },
			steps: [{ kind: "connect" }, { kind: "connect" }],
		}),

		await runClientCase({
			name: "request-before-connect",
			script: {},
			steps: [{ kind: "listTools" }, { kind: "ping" }, { kind: "notify", method: "notifications/initialized" }],
		}),

		await runClientCase({
			name: "request-after-close",
			script: { initialize: [INITIALIZE] },
			steps: [{ kind: "connect" }, { kind: "close" }, { kind: "ping" }, { kind: "listTools" }],
		}),

		await runClientCase({
			name: "server-closes-the-connection",
			script: { initialize: [INITIALIZE], "tools/call": [{ pending: true }] },
			steps: [
				{ kind: "connect" },
				{ kind: "serverClose" },
				{ kind: "callTool", tool: "after-close" },
				{ kind: "observeCloseCount" },
			],
		}),

		await runClientCase({
			name: "unknown-server-request-gets-method-not-found",
			script: { initialize: [INITIALIZE] },
			steps: [
				{ kind: "connect" },
				{ kind: "serverRequest", id: "unknown-1", method: "sampling/createMessage" },
				{ kind: "serverRequest", id: 77, method: "elicitation/create" },
			],
		}),

		await runClientCase({
			name: "server-notifications-reach-listeners",
			script: { initialize: [INITIALIZE] },
			steps: [
				{ kind: "connect" },
				{ kind: "serverNotify", method: "notifications/tools/list_changed" },
				{ kind: "serverNotify", method: "notifications/tools/list_changed", params: { reason: "changed" } },
				{ kind: "serverNotify", method: "notifications/resources/list_changed" },
				{ kind: "serverNotify", method: "notifications/message", params: { level: "info", data: "hi" } },
				{ kind: "serverNotify", method: "notifications/unheard", params: { x: 1 } },
			],
		}),

		await runClientCase({
			name: "progress-notification-is-delivered",
			script: {
				initialize: [INITIALIZE],
				// The answer carries progress updates first, with the request's own token. A token
				// nobody knows is ignored rather than reported.
				"tools/call": [
					{
						emit: [
							{ method: "notifications/progress", params: { progressToken: 2, progress: 1, total: 2 } },
							{
								method: "notifications/progress",
								params: { progressToken: "2", progress: 2, total: 2, message: "done" },
							},
							{ method: "notifications/progress", params: { progressToken: 999, progress: 1 } },
						],
						result: { content: [{ type: "text", text: "done" }] },
					},
				],
			},
			steps: [{ kind: "connect" }, { kind: "callToolWithProgress", tool: "slow", timeoutMs: 5_000 }],
		}),

		await runClientCase({
			name: "progress-token-goes-into-request-meta",
			script: { initialize: [INITIALIZE], "tools/call": [{ result: { content: [] } }] },
			steps: [{ kind: "connect" }, { kind: "callToolWithProgress", tool: "quick", timeoutMs: 5_000 }],
		}),

		await runClientCase({
			name: "existing-meta-survives-a-progress-token",
			script: { initialize: [INITIALIZE], "custom/method": [{ result: {} }] },
			steps: [
				{ kind: "connect" },
				{ kind: "request", method: "custom/method", params: { a: 1, _meta: { trace: "abc" } }, onProgress: true },
			],
		}),

		await runClientCase({
			name: "error-listener-sees-a-stray-response",
			script: { initialize: [INITIALIZE] },
			steps: [
				{ kind: "connect" },
				{ kind: "serverResponse", id: 999, result: {} },
				{ kind: "serverResponse", id: "text-id", result: {} },
			],
		}),

		await runClientCase({
			name: "close-listener-fires-once",
			script: { initialize: [INITIALIZE] },
			steps: [{ kind: "connect" }, { kind: "close" }, { kind: "close" }, { kind: "observeCloseCount" }],
		}),

		await runClientCase({
			name: "raw-request-and-response",
			script: {
				initialize: [INITIALIZE],
				"custom/method": [{ result: { echoed: true } }],
				"custom/no-params": [{ result: {} }],
			},
			steps: [
				{ kind: "connect" },
				{ kind: "request", method: "custom/method", params: { a: 1 } },
				{ kind: "request", method: "custom/no-params" },
			],
		}),

		await runClientCase({
			name: "custom-request-handler-answers-server-requests",
			script: { initialize: [INITIALIZE] },
			handlers: [{ method: "custom/echo", result: { doubled: 2 } }],
			steps: [
				{ kind: "connect" },
				{ kind: "serverRequest", id: "custom-1", method: "custom/echo", params: { x: 1 } },
			],
		}),

		await runClientCase({
			name: "cancelled-notification-aborts-an-incoming-handler",
			script: { initialize: [INITIALIZE] },
			handlers: [{ method: "custom/slow", aborted: true }],
			steps: [
				{ kind: "connect" },
				{ kind: "serverRequest", id: "slow-handler", method: "custom/slow" },
				{ kind: "serverNotify", method: "notifications/cancelled", params: { requestId: "slow-handler", reason: "user" } },
			],
		}),

		await runClientCase({
			name: "handler-error-becomes-an-jsonrpc-error",
			script: { initialize: [INITIALIZE] },
			handlers: [{ method: "custom/fail", error: { message: "handler exploded" } }],
			steps: [
				{ kind: "connect" },
				{ kind: "serverRequest", id: "fail-1", method: "custom/fail" },
			],
		}),
	];
}

/** `toLlmContent` for every block type, and the structured-content fallback. */
function contentCases() {
	const blocks = [
		{ type: "text", text: "hello", annotations: { priority: 1 } },
		{ type: "image", data: "aW1n", mimeType: "image/png", _meta: { x: 1 } },
		{ type: "audio", data: "YXVk", mimeType: "audio/wav" },
		{ type: "resource_link", uri: "file:///a.txt", name: "a.txt" },
		{ type: "resource", resource: { uri: "file:///b.txt", text: "inline" } },
		{ type: "resource", resource: { uri: "file:///c.png", mimeType: "image/png", blob: "Yw==" } },
		{ type: "resource", resource: { uri: "file:///d.bin", blob: "ZA==" } },
		{ type: "video", data: "eA==" },
	];
	const cases = [
		{ name: "all-block-types", content: blocks },
		{ name: "empty-with-array-structured", content: [], structuredContent: [1, 2] },
		{ name: "empty-with-null-structured", content: [], structuredContent: null },
		{ name: "empty-with-object-structured", content: [], structuredContent: { n: 1 } },
		{ name: "empty-with-string-structured", content: [], structuredContent: "text" },
		{ name: "empty-without-structured", content: [] },
		{ name: "structured-ignored-with-blocks", content: [{ type: "text", text: "n=1" }], structuredContent: { n: 1 } },
		{
			name: "nested-structured-json",
			content: [],
			structuredContent: { a: [1, { b: "two" }], c: null, d: true, e: 1.5, f: 1.0, g: 1e21 },
		},
		{ name: "empty-text-block", content: [{ type: "text", text: "" }] },
		{
			name: "resource-with-both-text-and-blob",
			content: [{ type: "resource", resource: { uri: "u", text: "t", blob: "Yg==" } }],
		},
		{
			name: "image-resource-suffix",
			content: [{ type: "resource", resource: { uri: "u", mimeType: "image/svg+xml", blob: "AA==" } }],
		},
		{ name: "unknown-block-keeps-its-type", content: [{ type: "video", data: "eA==", extra: 1 }] },
	];
	return cases.map((entry) => {
		// `toLlmContent` takes `Pick<CallToolResult, "content" | "structuredContent">`; an absent field
		// is distinct from an explicit `null`, so it is left out rather than set.
		const input = { content: entry.content };
		if ("structuredContent" in entry) input.structuredContent = entry.structuredContent;
		return { ...entry, result: toLlmContent(input) };
	});
}

/** `limitMcpContent` at and around the byte boundary, with and without a saver. */
async function outputLimitCases() {
	const image = { type: "image", data: "AAAA", mimeType: "image/png" };
	const cases = [];
	const texts = [
		{ name: "empty", text: "" },
		{ name: "one-short", text: "x".repeat(MCP_OUTPUT_MAX_BYTES - 1) },
		{ name: "exact", text: "x".repeat(MCP_OUTPUT_MAX_BYTES) },
		{ name: "one-over", text: `${"x".repeat(MCP_OUTPUT_MAX_BYTES)}y` },
		{ name: "two-over", text: `${"x".repeat(MCP_OUTPUT_MAX_BYTES)}yz` },
		{ name: "one-window-more", text: "x".repeat(MCP_OUTPUT_MAX_BYTES + 1024) },
		{ name: "double", text: "x".repeat(MCP_OUTPUT_MAX_BYTES * 2) },
		{ name: "lines", text: Array.from({ length: 3000 }, (_, index) => `line ${index + 1}`).join("\n") },
		{ name: "trailing-newline", text: `${"x".repeat(MCP_OUTPUT_MAX_BYTES)}\n` },
		{ name: "only-newlines", text: "\n".repeat(MCP_OUTPUT_MAX_BYTES + 1) },
		{ name: "multi-byte-boundary", text: `a${"é".repeat(20_000)}end` },
		{ name: "multi-byte-exact", text: "é".repeat(MCP_OUTPUT_MAX_BYTES / 2) },
		{ name: "multi-byte-odd", text: "é".repeat(MCP_OUTPUT_MAX_BYTES / 2 + 1) },
		{ name: "emoji", text: "🌍".repeat(10_000) },
		{ name: "cjk", text: "日本語".repeat(5000) },
		{
			name: "four-byte-at-the-cut",
			text: `${"x".repeat(MCP_OUTPUT_MAX_BYTES / 2)}🌍${"y".repeat(MCP_OUTPUT_MAX_BYTES)}`,
		},
	];
	for (const entry of texts) {
		const saved = await limitMcpContent([{ type: "text", text: entry.text }, image], async (data, extension) => {
			void data;
			return `/tmp/saved${extension}`;
		});
		const unsaved = await limitMcpContent([{ type: "text", text: entry.text }, image]);
		const failed = await limitMcpContent([{ type: "text", text: entry.text }, image], async () => {
			throw new Error("disk full");
		});
		cases.push({
			name: entry.name,
			text: entry.text,
			saved: { content: saved.content, fullOutputPath: saved.fullOutputPath ?? null },
			unsaved: { content: unsaved.content, fullOutputPath: unsaved.fullOutputPath ?? null },
			failed: { content: failed.content, fullOutputPath: failed.fullOutputPath ?? null },
		});
	}
	// Two text blocks are joined with a newline before the limit applies, and images follow it.
	const split = Array.from({ length: 3000 }, (_, index) => `line ${index + 1}`).join("\n");
	const cut = split.indexOf("\n", 100);
	const joined = await limitMcpContent(
		[{ type: "text", text: split.slice(0, cut) }, image, { type: "text", text: split.slice(cut + 1) }],
		async (data, extension) => {
			void data;
			return `/tmp/saved${extension}`;
		},
	);
	cases.push({
		name: "joined-blocks-with-image-between",
		text: split,
		saved: { content: joined.content, fullOutputPath: joined.fullOutputPath ?? null },
		unsaved: null,
		failed: null,
	});
	return cases;
}

/** Tool names, namespaces and summaries. */
function namingCases() {
	const names = [
		["docs", "search"],
		["my-server", "get.item/v2"],
		["server", "x".repeat(100)],
		["server", `${"x".repeat(100)}y`],
		["ser-ver", "x".repeat(100)],
		["ser_ver", "x".repeat(100)],
		["s", "a_b"],
		["s", "a-b"],
		["サーバー", "検索"],
		["a".repeat(60), "b".repeat(60)],
		["", ""],
		["s", "a".repeat(55)],
		["s", "a".repeat(56)],
	];
	const toolNameCases = names.map(([server, tool]) => {
		const plain = `mcp__${server}__${tool}`.replace(/[^A-Za-z0-9_]/g, "_");
		return {
			server,
			tool,
			name: createMcpToolName(server, tool),
			takenName: createMcpToolName(server, tool, (candidate) => candidate === plain),
		};
	});
	const namespaceCases = ["docs", "my-server", "my_server", "a.b", "サーバー", "-"].map((server) => ({
		server,
		namespace: mcpNamespace(server),
	}));
	const summaryCases = [
		[" Docs search.\nMore. ", "Ignored."],
		[undefined, "\n  Web search for current information.\nDetails."],
		["  ", "From instructions."],
		[undefined, undefined],
		["", ""],
		["\uFEFF leading bom", "ignored"],
		["\n\n", "after blank lines"],
		["one-liner", ""],
	].map(([description, instructions]) => ({
		description: description ?? null,
		instructions: instructions ?? null,
		summary: mcpServerSummary(description, instructions),
	}));
	return { toolNameCases, namespaceCases, summaryCases };
}

/** `validateMcpServerConfig` over every branch of the validator. */
function configCases() {
	const entries = [
		["files", { command: "npx", args: ["-y", "server"], env: { A: "1" }, cwd: "sub", enabled: false }],
		["files", { type: "stdio", command: "x" }],
		[
			"docs",
			{
				url: "https://example.com/mcp",
				headers: { Authorization: "Bearer token" },
				oauth: { clientId: "id", callbackPort: 8080, scope: "read" },
				timeout: 30,
				description: "Docs",
			},
		],
		["docs", { type: "http", url: "http://localhost:3000/mcp" }],
		["docs", { type: "streamable-http", url: "https://a.example/mcp" }],
		["s", { url: "https://a.example", command: "x" }],
		["s", { type: "stdio", url: "https://a.example", command: "x" }],
		["s", { type: "http", command: "x" }],
		["s", { type: "sse", url: "https://a.example/sse" }],
		["bad name", { command: "x" }],
		["with.dot", { command: "x" }],
		["", { command: "x" }],
		["s", "npx"],
		["s", []],
		["s", null],
		["s", {}],
		["s", { command: "x", enabled: "yes" }],
		["s", { command: "x", description: 1 }],
		["s", { command: "x", timeout: 0 }],
		["s", { command: "x", timeout: -1 }],
		["s", { command: "x", timeout: "30" }],
		["s", { command: "x", args: "a b" }],
		["s", { command: "x", args: ["a", 1] }],
		["s", { command: "x", env: { A: 1 } }],
		["s", { command: "x", env: "A=1" }],
		["s", { command: "x", cwd: 1 }],
		["s", { url: "file:///x" }],
		["s", { url: "not a url" }],
		["s", { url: "https://a.example", headers: { A: 1 } }],
		["s", { url: "https://a.example", headers: "A: 1" }],
		["s", { url: "https://a.example", oauth: "x" }],
		["s", { url: "https://a.example", oauth: null }],
		["s", { url: "https://a.example", oauth: { clientId: 1 } }],
		["s", { url: "https://a.example", oauth: { clientSecret: 1 } }],
		["s", { url: "https://a.example", oauth: { callbackPort: 70000 } }],
		["s", { url: "https://a.example", oauth: { callbackPort: 0 } }],
		["s", { url: "https://a.example", oauth: { callbackPort: 8080.5 } }],
		["s", { url: "https://a.example", oauth: { callbackPort: "8080" } }],
		["s", { url: "https://a.example", oauth: { callbackUrl: "https://localhost/callback" } }],
		["s", { url: "https://a.example", oauth: { callbackUrl: "http://example.com/callback" } }],
		["s", { url: "https://a.example", oauth: { callbackUrl: "http://localhost/callback?x=1" } }],
		["s", { url: "https://a.example", oauth: { callbackUrl: "http://localhost/cb#frag" } }],
		["s", { url: "https://a.example", oauth: { callbackUrl: "not a url" } }],
		["s", { url: "https://a.example", oauth: { callbackUrl: "http://[::1]:8080/cb", callbackPort: 8080 } }],
		["s", { url: "https://a.example", oauth: { callbackUrl: "http://localhost:8080/cb", callbackPort: 9090 } }],
		["s", { url: "https://a.example", oauth: { callbackUrl: "http://localhost/cb", callbackPort: 9090 } }],
		["s", { url: "https://a.example", oauth: { scope: 1 } }],
		["s", { url: "https://a.example", oauth: { clientName: " " } }],
		["s", { url: "https://a.example", oauth: { clientName: "app" } }],
		["s", { url: "https://a.example", oauth: { clientRegistration: "x" } }],
		["s", { url: "https://a.example", oauth: { clientRegistration: "auto" } }],
		["s", { url: "https://a.example", oauth: { clientRegistration: "dcr", clientName: "app" } }],
		["s", { url: "https://a.example", oauth: { clientRegistration: "cimd" } }],
		["s", { url: "https://a.example", oauth: { clientRegistration: "cimd", clientId: "id" } }],
		["s", { url: "https://a.example", oauth: { clientRegistration: "cimd", clientName: "app" } }],
		["s", { url: "https://a.example", oauth: { authServerMetadataUrl: "http://auth.example/.well-known/x" } }],
		["s", { url: "https://a.example", oauth: { authServerMetadataUrl: "http://127.0.0.1/.well-known/x" } }],
		["s", { url: "https://a.example", oauth: { authServerMetadataUrl: "https://auth.example/.well-known/x" } }],
		["s", { url: "https://a.example", oauth: { authServerMetadataUrl: "not a url" } }],
		["s", { command: "x", shared: true, runOn: "host" }],
		["named_with-dash", { command: "x" }],
		["named_with_underscore", { command: "x" }],
	];
	const cases = entries.map(([name, raw]) => {
		const result = validateMcpServerConfig(name, raw);
		return {
			name,
			raw,
			kind: result.kind,
			...(result.kind === "invalid" ? { error: result.error } : { config: result.config }),
		};
	});
	// The `cimd` path with the application's check, the only way `cimd` is accepted.
	const checked = [];
	const options = {
		checkMetadataDocumentCallback: (callbackUrl) => {
			checked.push(callbackUrl ?? null);
			return callbackUrl?.endsWith("/other") ? "the documents do not list it" : undefined;
		},
	};
	const withCheck = [
		["s", { url: "https://a.example", oauth: { clientRegistration: "cimd" } }],
		["s", { url: "https://a.example", oauth: { clientRegistration: "cimd", callbackUrl: "http://localhost/other" } }],
		["s", { url: "https://a.example", oauth: { clientRegistration: "cimd", callbackUrl: "http://localhost/cb" } }],
	].map(([name, raw]) => {
		const result = validateMcpServerConfig(name, raw, options);
		return {
			name,
			raw,
			kind: result.kind,
			...(result.kind === "invalid" ? { error: result.error } : { config: result.config }),
		};
	});
	const overrides = [
		{ enabled: false },
		{},
		{ command: "x" },
		{ url: "https://a.example" },
		{ type: "stdio", enabled: false },
		{ type: "http", url: "https://a.example" },
	].map((entry) => ({ entry, override: isMcpServerOverride(entry) }));
	return { cases, withCheck, checked, overrides };
}

/** `normalizeMcpInputSchema`, `createMcpResultSchema` and `toMcpModelContent`. */
async function schemaAndContentCases() {
	const inputSchemas = [
		{},
		{ type: "object" },
		{
			type: "object",
			properties: { query: { type: "string" } },
			required: ["query"],
			additionalProperties: false,
		},
		{ properties: { a: {} }, $defs: { x: {} } },
		{ type: "string" },
		{ properties: {} },
	].map((schema) => ({ schema, result: normalizeMcpInputSchema(schema) }));

	const resultSchemas = [
		undefined,
		{},
		{
			type: "object",
			properties: {
				hits: { type: "array", items: { $ref: "#/$defs/Hit" } },
				children: { type: "array", items: { $ref: "#" } },
				default: { $ref: "#/definitions/Hit" },
				remote: { $ref: "https://example.com/schema.json" },
				enumerated: { enum: [{ $ref: "#/nope" }] },
			},
			$defs: { Hit: { type: "object", default: { $ref: "#/stays" } } },
			definitions: { Hit: { type: "object" } },
		},
		{ type: "array", items: [{ $ref: "#/$defs/A" }] },
		// A `$ref` that is not local is left alone, including one below `#` that is not a pointer.
		{ properties: { a: { $ref: "#stays" }, b: { $ref: "#/" }, c: { $ref: 5 } } },
	].map((schema) => ({ schema: schema ?? null, result: createMcpResultSchema(schema) }));

	const link = {
		type: "resource_link",
		uri: "docs://guide",
		name: "guide",
		title: "The Guide",
		mimeType: "text/markdown",
		size: 2048,
		description: "How to use it",
	};
	const pdf = {
		type: "resource",
		resource: { uri: "file:///r/report.pdf", mimeType: "application/pdf", blob: "JVBERg==" },
	};
	const jsonBlob = Buffer.from('{"a":1}').toString("base64");
	const modelContent = [];
	const runModel = async (name, content, options = {}) => {
		const saved = [];
		const saveOutput = async (data, extension) => {
			saved.push({ data: Buffer.from(data).toString("base64"), extension });
			if (options.fail) throw new Error("disk full");
			return `/tmp/saved${extension}`;
		};
		const result = await toMcpModelContent(
			"docs",
			{ content, structuredContent: options.structuredContent },
			{
				...(options.save ? { saveOutput } : {}),
				...(options.readTool ? { readResourceTool: options.readTool } : {}),
			},
		);
		modelContent.push({ name, content, options, result, saved });
	};
	await runModel("link-with-read-tool", [link], { readTool: "read_mcp_resource" });
	await runModel("link-minimal", [{ type: "resource_link", uri: "file:///a", name: "a" }]);
	await runModel("link-no-title-no-mime", [{ type: "resource_link", uri: "u", name: "n", size: 512 }]);
	await runModel("link-empty-description", [{ type: "resource_link", uri: "u", name: "n", description: "" }]);
	await runModel(
		"binary-saved-and-text-blob",
		[
			pdf,
			{
				type: "resource",
				resource: { uri: "docs://data", mimeType: "application/json; charset=utf-8", blob: jsonBlob },
			},
			{ type: "resource", resource: { uri: "docs://logo", mimeType: "image/png", blob: "AAAA" } },
			{ type: "resource", resource: { uri: "docs://raw", blob: "AAAA" } },
		],
		{ save: true },
	);
	await runModel("binary-without-saver", [pdf]);
	await runModel("binary-save-fails", [pdf], { save: true, fail: true });
	await runModel("structured-without-blocks", [], { structuredContent: [{ id: 1 }] });
	await runModel("empty-without-structured", []);
	await runModel("sizes", [
		{ type: "resource_link", uri: "u1", name: "n1", size: 0 },
		{ type: "resource_link", uri: "u2", name: "n2", size: 1023 },
		{ type: "resource_link", uri: "u3", name: "n3", size: 1024 },
		{ type: "resource_link", uri: "u4", name: "n4", size: 1536 },
		{ type: "resource_link", uri: "u5", name: "n5", size: 1024 * 1024 },
		{ type: "resource_link", uri: "u6", name: "n6", size: 1024 * 1024 * 1.5 },
		{ type: "resource_link", uri: "u7", name: "n7", size: 256 },
		{ type: "resource_link", uri: "u8", name: "n8", size: 1024 * 1024 * 1.25 },
	]);
	await runModel("text-mime-suffixes", [
		{
			type: "resource",
			resource: { uri: "docs://a", mimeType: "text/plain", blob: Buffer.from("plain").toString("base64") },
		},
		{
			type: "resource",
			resource: { uri: "docs://b", mimeType: "application/ld+json", blob: Buffer.from("{}").toString("base64") },
		},
		{
			type: "resource",
			resource: { uri: "docs://c", mimeType: "image/svg+xml", blob: Buffer.from("<svg/>").toString("base64") },
		},
		{
			type: "resource",
			resource: { uri: "docs://d", mimeType: " TEXT/PLAIN ", blob: Buffer.from("up").toString("base64") },
		},
		{
			type: "resource",
			resource: { uri: "docs://e", mimeType: "application/pdf", blob: Buffer.from("not text").toString("base64") },
		},
	]);
	await runModel(
		"extensions",
		[
			{ type: "resource", resource: { uri: "file:///a.tar.gz", blob: "AAAA" } },
			{ type: "resource", resource: { uri: "file:///a.verylongextension", blob: "AAAA" } },
			{ type: "resource", resource: { uri: "https://x/a?b=.png", blob: "AAAA" } },
			{ type: "resource", resource: { uri: "docs://noextension", blob: "AAAA" } },
			{ type: "resource", resource: { uri: "file:///a.", blob: "AAAA" } },
		],
		{ save: true },
	);
	await runModel(
		"invalid-base64-blob",
		[{ type: "resource", resource: { uri: "docs://bad", mimeType: "application/octet-stream", blob: "!!!" } }],
		{ save: true },
	);

	return { inputSchemas, resultSchemas, modelContent };
}

export async function generate() {
	return {
		meta: {
			latestProtocolVersion: "2025-11-25",
			maxOutputBytes: MCP_OUTPUT_MAX_BYTES,
			listenedMethods: LISTENED_METHODS,
		},
		client: await clientCases(),
		content: contentCases(),
		outputLimit: await outputLimitCases(),
		naming: namingCases(),
		config: configCases(),
		schemas: await schemaAndContentCases(),
	};
}
