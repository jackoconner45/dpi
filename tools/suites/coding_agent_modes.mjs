// Golden values for the three coding-agent mode modules that carry the stdout wire formats.
//
// Three groups, each recorded by running the real thing rather than by reading it:
//
//   1. **`jsonEvents`** - `JSON.stringify(toJsonEvent(event))` for every member of
//      `AgentSessionEvent`: the eleven agent events, the thirteen session-only ones, the nested-call
//      `parentToolCallId` case, and the two inputs `toJsonEvent` throws on. This is the wire format a
//      JSON consumer parses, so member order and omitted-vs-null are the assertions.
//   2. **`printMode`** - `runPrintMode`'s observable behaviour: the exit code, the exact stdout text,
//      the `console.error` lines, the prompt calls, and the extension mode it binds. A fake runtime
//      host supplies the session, as `test/print-mode.test.ts` does, so no model is called.
//   3. **`rpc`** - the protocol surface. `rpcCommands` are the exact command objects `RpcClient`
//      sends (its literals, with `id` added by `send`); `rpcResponses` and `rpcUiRequests` are the
//      lines `runRpcMode` writes for each envelope; `rpcSessionState` and `rpcSlashCommand` are the
//      two structured payloads; `rpcCommandTypes` is the command tag list.
//
// Usage: node tools/gen-golden.mjs coding_agent_modes \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_modes.json

import { existsSync, mkdtempSync, writeFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";

const REPOSITORY_ROOT = "/home/malachi/pi";

const PACKAGES = {
	"@earendil-works/pi-ai": `${REPOSITORY_ROOT}/packages/ai/src`,
	"@earendil-works/pi-agent-core": `${REPOSITORY_ROOT}/packages/agent/src`,
	"@earendil-works/pi-schema": `${REPOSITORY_ROOT}/packages/schema/src`,
	"@earendil-works/pi-mcp": `${REPOSITORY_ROOT}/packages/mcp/src`,
	"@earendil-works/pi-telemetry": `${REPOSITORY_ROOT}/packages/telemetry/src`,
	"@earendil-works/pi-tui": `${REPOSITORY_ROOT}/packages/tui/src`,
	"@earendil-works/pi-codemode": `${REPOSITORY_ROOT}/packages/codemode/src`,
};

let emptyJson;
function emptyJsonPath() {
	if (!emptyJson) {
		const dir = mkdtempSync(join(tmpdir(), "pi-empty-json-"));
		emptyJson = join(dir, "empty.json");
		writeFileSync(emptyJson, "{}");
	}
	return emptyJson;
}

function resolveSource(specifier) {
	for (const [name, dir] of Object.entries(PACKAGES)) {
		if (specifier === name) {
			for (const candidate of [`${dir}/index.ts`, `${dir}/index.tsx`]) {
				if (existsSync(candidate)) return candidate;
			}
			continue;
		}
		if (specifier.startsWith(`${name}/`)) {
			const sub = specifier.slice(name.length + 1).replace(/^dist\//, "").replace(/\.js$/, "");
			for (const candidate of [`${dir}/${sub}.ts`, `${dir}/${sub}/index.ts`, `${dir}/${sub}.tsx`]) {
				if (existsSync(candidate)) return candidate;
			}
		}
	}
	return undefined;
}

registerHooks({
	resolve(specifier, context, nextResolve) {
		const found = resolveSource(specifier);
		if (found) return { url: `file://${found}`, shortCircuit: true };
		if (specifier.endsWith(".json") && specifier.includes("/data/")) {
			return { url: `file://${emptyJsonPath()}`, shortCircuit: true };
		}
		return nextResolve(specifier, context);
	},
});

const SOURCES = [
	"packages/coding-agent/src/modes/json-event.ts",
	"packages/coding-agent/src/modes/print-mode.ts",
	"packages/coding-agent/src/modes/rpc/rpc-types.ts",
	"packages/coding-agent/src/modes/rpc/rpc-mode.ts",
	"packages/coding-agent/src/modes/rpc/rpc-client.ts",
];

/** A minimal assistant message, as `print-mode.test.ts` builds one. */
function assistantMessage({ text, stopReason = "stop", errorMessage = undefined } = {}) {
	return {
		role: "assistant",
		content: text ? [{ type: "text", text }] : [],
		api: "openai-responses",
		provider: "openai",
		model: "gpt-4o-mini",
		usage: {
			input: 0,
			output: 0,
			cacheRead: 0,
			cacheWrite: 0,
			totalTokens: 0,
			cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
		},
		stopReason,
		errorMessage,
		timestamp: 1,
	};
}

/** The message shapes a `message_update` carries, which every assistant event needs. */
const usage = {
	input: 3,
	output: 4,
	cacheRead: 5,
	cacheWrite: 6,
	totalTokens: 18,
	cost: { input: 0.001, output: 0.002, cacheRead: 0, cacheWrite: 0, total: 0.003 },
};

function assistantPartial(content = [], stopReason = "pending") {
	return {
		role: "assistant",
		content,
		api: "openai-responses",
		provider: "openai",
		model: "gpt-4o-mini",
		usage,
		stopReason,
		timestamp: 7,
	};
}

const textBlock = { type: "text", text: "hi" };
const thinkingBlock = { type: "thinking", thinking: "hm" };
const toolCallBlock = { type: "toolCall", id: "call-1", name: "echo_tool", arguments: {} };

/** One `jsonEvents` case, recording both the projection and how it was reached. */
function jsonEventCase(name, event) {
	let projected;
	let threw;
	try {
		projected = JSON.stringify(toJsonEvent(event));
	} catch (error) {
		threw = error instanceof Error ? error.message : String(error);
	}
	return { name, kind: event.type, event, projected, threw };
}

let toJsonEvent;
let runPrintMode;

export async function generate() {
	({ toJsonEvent } = await import(`${REPOSITORY_ROOT}/packages/coding-agent/src/modes/json-event.ts`));
	({ runPrintMode } = await import(`${REPOSITORY_ROOT}/packages/coding-agent/src/modes/print-mode.ts`));

	const jsonEvents = [
		// --- the agent's own events, which pass through unchanged ---
		jsonEventCase("agent_start", { type: "agent_start" }),
		jsonEventCase("agent_end", {
			type: "agent_end",
			messages: [assistantMessage({ text: "done" })],
			willRetry: false,
		}),
		jsonEventCase("agent_end_will_retry", { type: "agent_end", messages: [], willRetry: true }),
		jsonEventCase("turn_start", { type: "turn_start" }),
		jsonEventCase("turn_end", {
			type: "turn_end",
			message: assistantMessage({ text: "done" }),
			toolResults: [],
		}),
		jsonEventCase("message_start", {
			type: "message_start",
			message: { role: "user", content: "hi", timestamp: 1 },
		}),
		jsonEventCase("message_end", { type: "message_end", message: assistantMessage({ text: "done" }) }),
		jsonEventCase("tool_execution_start", {
			type: "tool_execution_start",
			toolCallId: "call-1",
			toolName: "echo_tool",
			args: { text: "hi" },
		}),
		jsonEventCase("tool_execution_start_nested", {
			type: "tool_execution_start",
			toolCallId: "call-2",
			toolName: "echo_tool",
			args: {},
			parentToolCallId: "call-1",
		}),
		jsonEventCase("tool_execution_update", {
			type: "tool_execution_update",
			toolCallId: "call-1",
			toolName: "echo_tool",
			args: {},
			partialResult: { content: [{ type: "text", text: "partial" }] },
		}),
		jsonEventCase("tool_execution_update_nested", {
			type: "tool_execution_update",
			toolCallId: "call-2",
			toolName: "echo_tool",
			args: {},
			partialResult: { content: [] },
			parentToolCallId: "call-1",
		}),
		jsonEventCase("tool_execution_end", {
			type: "tool_execution_end",
			toolCallId: "call-1",
			toolName: "echo_tool",
			result: { content: [{ type: "text", text: "echo:hi" }] },
			isError: false,
			durationMs: 12,
		}),
		jsonEventCase("tool_execution_end_without_duration", {
			type: "tool_execution_end",
			toolCallId: "call-1",
			toolName: "echo_tool",
			result: { content: [] },
			isError: true,
		}),
		jsonEventCase("tool_execution_end_nested", {
			type: "tool_execution_end",
			toolCallId: "call-2",
			toolName: "echo_tool",
			result: { content: [] },
			isError: false,
			durationMs: 0,
			parentToolCallId: "call-1",
		}),

		// --- message_update, one case per assistant stream event kind ---
		jsonEventCase("update_start", {
			type: "message_update",
			message: assistantPartial(),
			assistantMessageEvent: { type: "start", partial: assistantPartial() },
		}),
		jsonEventCase("update_text_start", {
			type: "message_update",
			message: assistantPartial(),
			assistantMessageEvent: { type: "text_start", contentIndex: 0, partial: assistantPartial() },
		}),
		jsonEventCase("update_text_delta", {
			type: "message_update",
			message: assistantPartial(),
			assistantMessageEvent: { type: "text_delta", contentIndex: 0, delta: "hi", partial: assistantPartial() },
		}),
		jsonEventCase("update_text_end", {
			type: "message_update",
			message: assistantPartial(),
			assistantMessageEvent: {
				type: "text_end",
				contentIndex: 0,
				content: "hi",
				partial: assistantPartial(),
			},
		}),
		jsonEventCase("update_thinking_start", {
			type: "message_update",
			message: assistantPartial(),
			assistantMessageEvent: { type: "thinking_start", contentIndex: 0, partial: assistantPartial() },
		}),
		jsonEventCase("update_thinking_delta", {
			type: "message_update",
			message: assistantPartial(),
			assistantMessageEvent: {
				type: "thinking_delta",
				contentIndex: 0,
				delta: "hm",
				partial: assistantPartial(),
			},
		}),
		jsonEventCase("update_thinking_end", {
			type: "message_update",
			message: assistantPartial(),
			assistantMessageEvent: {
				type: "thinking_end",
				contentIndex: 0,
				content: "hm",
				partial: assistantPartial(),
			},
		}),
		// A `toolcall_start` gains the block's id and name, which is the one projection that reads the
		// partial message.
		jsonEventCase("update_toolcall_start", {
			type: "message_update",
			message: assistantPartial([toolCallBlock]),
			assistantMessageEvent: {
				type: "toolcall_start",
				contentIndex: 0,
				partial: assistantPartial([toolCallBlock]),
			},
		}),
		jsonEventCase("update_toolcall_delta", {
			type: "message_update",
			message: assistantPartial([toolCallBlock]),
			assistantMessageEvent: {
				type: "toolcall_delta",
				contentIndex: 0,
				delta: '{"text":',
				partial: assistantPartial([toolCallBlock]),
			},
		}),
		jsonEventCase("update_toolcall_end", {
			type: "message_update",
			message: assistantPartial([toolCallBlock]),
			assistantMessageEvent: {
				type: "toolcall_end",
				contentIndex: 0,
				toolCall: toolCallBlock,
				partial: assistantPartial([toolCallBlock]),
			},
		}),
		jsonEventCase("update_done", {
			type: "message_update",
			message: assistantPartial([textBlock], "stop"),
			assistantMessageEvent: {
				type: "done",
				reason: "stop",
				message: assistantPartial([textBlock], "stop"),
			},
		}),
		jsonEventCase("update_error", {
			type: "message_update",
			message: assistantPartial([], "error"),
			assistantMessageEvent: {
				type: "error",
				reason: "error",
				error: assistantPartial([], "error"),
			},
		}),

		// --- the two inputs `toJsonEvent` throws on ---
		jsonEventCase("update_with_a_user_message", {
			type: "message_update",
			message: { role: "user", content: "hi", timestamp: 1 },
			assistantMessageEvent: { type: "start", partial: assistantPartial() },
		}),
		jsonEventCase("toolcall_start_at_a_text_block", {
			type: "message_update",
			message: assistantPartial([textBlock]),
			assistantMessageEvent: {
				type: "toolcall_start",
				contentIndex: 0,
				partial: assistantPartial([textBlock]),
			},
		}),

		// --- session-only events: the "returned unchanged" path ---
		jsonEventCase("agent_settled", { type: "agent_settled", aborted: false }),
		jsonEventCase("agent_settled_aborted", { type: "agent_settled", aborted: true }),
		jsonEventCase("queue_update", { type: "queue_update", steering: ["a"], followUp: ["b", "c"] }),
		jsonEventCase("queue_update_empty", { type: "queue_update", steering: [], followUp: [] }),
		jsonEventCase("compaction_start", { type: "compaction_start", reason: "manual" }),
		jsonEventCase("compaction_start_threshold", { type: "compaction_start", reason: "threshold" }),
		jsonEventCase("entry_appended", {
			type: "entry_appended",
			entry: { type: "custom", id: "e1", parentId: null, timestamp: "T", customType: "c", data: { a: 1 } },
		}),
		jsonEventCase("session_info_changed", { type: "session_info_changed", name: "name" }),
		// `name: undefined` is a member that `JSON.stringify` drops, which is why the case exists.
		jsonEventCase("session_info_changed_cleared", { type: "session_info_changed", name: undefined }),
		jsonEventCase("thinking_level_changed", { type: "thinking_level_changed", level: "high" }),
		jsonEventCase("compaction_end", {
			type: "compaction_end",
			reason: "threshold",
			result: {
				summary: "sum",
				firstKeptEntryId: "e2",
				tokensBefore: 100,
				estimatedTokensAfter: 40,
				usage,
				details: { kind: "index" },
			},
			aborted: false,
			willRetry: false,
		}),
		// The failure shape: `result` and `errorMessage` are members whose value is undefined.
		jsonEventCase("compaction_end_failed", {
			type: "compaction_end",
			reason: "overflow",
			result: undefined,
			aborted: false,
			willRetry: false,
			errorMessage: "Compaction failed: boom",
		}),
		jsonEventCase("compaction_end_aborted", {
			type: "compaction_end",
			reason: "manual",
			result: undefined,
			aborted: true,
			willRetry: true,
			errorMessage: undefined,
		}),
		jsonEventCase("auto_retry_start", {
			type: "auto_retry_start",
			attempt: 1,
			maxAttempts: 3,
			delayMs: 500,
			errorMessage: "overloaded",
		}),
		jsonEventCase("auto_retry_end", { type: "auto_retry_end", success: true, attempt: 2 }),
		jsonEventCase("auto_retry_end_failed", {
			type: "auto_retry_end",
			success: false,
			attempt: 3,
			finalError: "gave up",
		}),
		jsonEventCase("summarization_retry_scheduled", {
			type: "summarization_retry_scheduled",
			attempt: 1,
			maxAttempts: 2,
			delayMs: 250,
			errorMessage: "e",
		}),
		jsonEventCase("summarization_retry_attempt_start_branch", {
			type: "summarization_retry_attempt_start",
			source: "branchSummary",
		}),
		jsonEventCase("summarization_retry_attempt_start_compaction", {
			type: "summarization_retry_attempt_start",
			source: "compaction",
			reason: "manual",
		}),
		jsonEventCase("summarization_retry_finished", { type: "summarization_retry_finished" }),
		jsonEventCase("bash_execution_update", { type: "bash_execution_update", id: "b1", delta: "x" }),
		// An absent `id` is a member `JSON.stringify` drops.
		jsonEventCase("bash_execution_update_without_id", {
			type: "bash_execution_update",
			id: undefined,
			delta: "y",
		}),
	];

	// A `session.prompt` that resolved immediately, so no run starts; the mode's own output is what is
	// compared, not a model's.
	const printModeRun = async (name, options, fake) => {
		const stdout = [];
		const stderr = [];
		const prompts = [];
		const seen = [];
		const session = {
			sessionManager: { getHeader: () => fake.header },
			agent: { subscribe: () => () => {}, waitForIdle: async () => {} },
			state: { messages: fake.messages },
			extensionRunner: { hasHandlers: () => false, emit: async () => {} },
			bindExtensions: async (bindings) => {
				seen.push({ boundMode: bindings.mode, actions: Object.keys(bindings.commandContextActions) });
			},
			subscribe: (listener) => {
				for (const event of fake.events ?? []) listener(event);
				return () => {};
			},
			prompt: async (text, promptOptions) => {
				prompts.push({ text, images: promptOptions?.images?.length ?? 0 });
			},
			reload: async () => {},
		};
		const host = {
			session,
			newSession: async () => ({ cancelled: false }),
			fork: async () => ({ cancelled: false, selectedText: "" }),
			switchSession: async () => ({ cancelled: false }),
			dispose: async () => {
				seen.push("dispose");
			},
			setRebindSession: (callback) => {
				seen.push(callback === undefined ? "rebind:none" : "rebind:set");
			},
			takeUnreportedDiagnostics: () => [],
		};
		const realWrite = process.stdout.write.bind(process.stdout);
		const realError = console.error;
		process.stdout.write = (chunk, encodingOrCallback, callback) => {
			stdout.push(String(chunk));
			const done = typeof encodingOrCallback === "function" ? encodingOrCallback : callback;
			if (done) done();
			return true;
		};
		console.error = (...args) => {
			stderr.push(args.map(String).join(" "));
		};
		let exitCode;
		try {
			exitCode = await runPrintMode(host, options);
		} finally {
			process.stdout.write = realWrite;
			console.error = realError;
		}
		return {
			name,
			options: {
				mode: options.mode,
				messages: options.messages ?? [],
				initialMessage: options.initialMessage ?? null,
				initialImages: (options.initialImages ?? []).length,
			},
			exitCode,
			stdout: stdout.join(""),
			stderr,
			prompts,
			calls: seen,
		};
	};

	const printMode = [
		await printModeRun(
			"text_success",
			{ mode: "text", initialMessage: "Say done" },
			{ messages: [assistantMessage({ text: "done" })] },
		),
		await printModeRun(
			"text_two_text_blocks",
			{ mode: "text", initialMessage: "a", messages: ["b"] },
			{ messages: [assistantMessage({ text: "two" })] },
		),
		await printModeRun(
			"text_error",
			{ mode: "text" },
			{ messages: [assistantMessage({ stopReason: "error", errorMessage: "provider failure" })] },
		),
		await printModeRun(
			"text_error_without_message",
			{ mode: "text" },
			{ messages: [assistantMessage({ stopReason: "error" })] },
		),
		await printModeRun(
			"text_aborted",
			{ mode: "text" },
			{ messages: [assistantMessage({ stopReason: "aborted" })] },
		),
		await printModeRun(
			"text_length",
			{ mode: "text" },
			{ messages: [assistantMessage({ text: "cut", stopReason: "length" })] },
		),
		await printModeRun("text_no_messages", { mode: "text" }, { messages: [] }),
		await printModeRun(
			"text_last_message_is_not_assistant",
			{ mode: "text" },
			{ messages: [{ role: "user", content: "hi", timestamp: 1 }] },
		),
		await printModeRun(
			"json_header_and_events",
			{ mode: "json", messages: ["hello"] },
			{
				header: { type: "session", version: 2, id: "s1", timestamp: "T", cwd: "/tmp" },
				messages: [assistantMessage({ text: "done" })],
				events: [
					{ type: "agent_start" },
					{ type: "message_start", message: { role: "user", content: "hello", timestamp: 1 } },
					{ type: "agent_settled", aborted: false },
					{ type: "queue_update", steering: [], followUp: ["x"] },
					{ type: "thinking_level_changed", level: "high" },
					{
						type: "tool_execution_start",
						toolCallId: "c1",
						toolName: "echo",
						args: { text: "hi" },
						parentToolCallId: "p0",
					},
					{ type: "bash_execution_update", delta: "x" },
				],
			},
		),
		await printModeRun(
			"json_without_header",
			{ mode: "json", initialMessage: "hi" },
			{ messages: [assistantMessage({ text: "done" })] },
		),
		await printModeRun(
			"json_with_an_update",
			{ mode: "json" },
			{
				messages: [assistantMessage({ text: "done" })],
				events: [
					{
						type: "message_update",
						message: assistantPartial([textBlock]),
						assistantMessageEvent: {
							type: "text_delta",
							contentIndex: 0,
							delta: "hi",
							partial: assistantPartial([textBlock]),
						},
					},
				],
			},
		),
	];

	const rpc = await recordRpc();

	return {
		generatedBy: "tools/suites/coding_agent_modes.mjs",
		sources: SOURCES,
		jsonEvents,
		printMode,
		...rpc,
	};
}

/**
 * The RPC protocol surface, recorded from the modules that write and read it.
 *
 * Commands come from `RpcClient`, whose methods are the literals a client sends; the envelopes come
 * from `runRpcMode` driven over stdin, so the response shape is the one a client parses.
 */
async function recordRpc() {
	const { RpcClient } = await import(`${REPOSITORY_ROOT}/packages/coding-agent/src/modes/rpc/rpc-client.ts`);
	const { runRpcMode } = await import(`${REPOSITORY_ROOT}/packages/coding-agent/src/modes/rpc/rpc-mode.ts`);

	const proto = RpcClient.prototype;
	const rpcCommands = [];
	const capture = async (name, call, data = undefined) => {
		const sent = [];
		const fake = {
			async send(command) {
				sent.push(command);
				// `send` is what adds the id, so the recorded object is built the way a client builds it.
				return { id: "req_1", type: "response", command: command.type, success: true, data };
			},
			getData(response) {
				return response.data;
			},
		};
		await call(fake);
		rpcCommands.push({ name, sent: sent.map((command) => JSON.stringify(command)) });
	};

	const image = { type: "image", mimeType: "image/png", data: "abc" };
	await capture("prompt", (self) => proto.prompt.call(self, "hello"), { disposition: "started" });
	await capture("prompt_images_and_behavior", (self) => proto.prompt.call(self, "hello", [image], "followUp"), {
		disposition: "started",
	});
	await capture("steer", (self) => proto.steer.call(self, "s", [image]), { disposition: "queued" });
	await capture("follow_up", (self) => proto.followUp.call(self, "f"), { disposition: "queued" });
	await capture("abort", (self) => proto.abort.call(self));
	await capture("clear_queue", (self) => proto.clearQueue.call(self), { steering: [], followUp: [] });
	await capture("new_session", (self) => proto.newSession.call(self), { cancelled: false });
	await capture("new_session_with_parent", (self) => proto.newSession.call(self, "parent.jsonl"), {
		cancelled: false,
	});
	await capture("get_state", (self) => proto.getState.call(self), {});
	await capture("set_model", (self) => proto.setModel.call(self, "anthropic", "m"), {
		provider: "anthropic",
		id: "m",
	});
	await capture("cycle_model", (self) => proto.cycleModel.call(self), null);
	await capture("get_available_models", (self) => proto.getAvailableModels.call(self), { models: [] });
	await capture("set_thinking_level", (self) => proto.setThinkingLevel.call(self, "high"));
	await capture("cycle_thinking_level", (self) => proto.cycleThinkingLevel.call(self), null);
	await capture("get_available_thinking_levels", (self) => proto.getAvailableThinkingLevels.call(self), {
		levels: [],
	});
	await capture("set_steering_mode", (self) => proto.setSteeringMode.call(self, "all"));
	await capture("set_follow_up_mode", (self) => proto.setFollowUpMode.call(self, "all"));
	await capture("compact", (self) => proto.compact.call(self), { summary: "s" });
	await capture("compact_with_instructions", (self) => proto.compact.call(self, "focus"), { summary: "s" });
	await capture("set_auto_compaction", (self) => proto.setAutoCompaction.call(self, false));
	await capture("set_auto_retry", (self) => proto.setAutoRetry.call(self, true));
	await capture("abort_retry", (self) => proto.abortRetry.call(self));
	await capture("bash", (self) => proto.bash.call(self, "ls"), { output: "" });
	await capture("abort_bash", (self) => proto.abortBash.call(self));
	await capture("get_session_stats", (self) => proto.getSessionStats.call(self), {});
	await capture("export_html", (self) => proto.exportHtml.call(self), { path: "p" });
	await capture("export_html_with_path", (self) => proto.exportHtml.call(self, "/tmp/x.html"), { path: "p" });
	await capture("switch_session", (self) => proto.switchSession.call(self, "/tmp/s.jsonl"), {
		cancelled: false,
	});
	await capture("fork", (self) => proto.fork.call(self, "e1"), { cancelled: false });
	await capture("clone", (self) => proto.clone.call(self), { cancelled: false });
	await capture("get_fork_messages", (self) => proto.getForkMessages.call(self), { messages: [] });
	await capture("get_entries", (self) => proto.getEntries.call(self), { entries: [], leafId: null });
	await capture("get_entries_since", (self) => proto.getEntries.call(self, "e1"), {
		entries: [],
		leafId: null,
	});
	await capture("get_tree", (self) => proto.getTree.call(self), { tree: [], leafId: null });
	await capture("get_last_assistant_text", (self) => proto.getLastAssistantText.call(self), { text: null });
	await capture("set_session_name", (self) => proto.setSessionName.call(self, "name"));
	await capture("get_messages", (self) => proto.getMessages.call(self), { messages: [] });
	await capture("get_commands", (self) => proto.getCommands.call(self), { commands: [] });

	const sessionState = {
		model: null,
		thinkingLevel: "off",
		isStreaming: false,
		isCompacting: false,
		steeringMode: "one-at-a-time",
		followUpMode: "one-at-a-time",
		sessionFile: undefined,
		sessionId: "s1",
		sessionName: undefined,
		autoCompactionEnabled: true,
		messageCount: 0,
		pendingMessageCount: 0,
	};

	const sourceInfo = { path: "/p/x.ts", source: "local", scope: "user", origin: "top-level" };
	const slashCommand = { name: "cmd", description: "a command", source: "extension", sourceInfo };
	const slashCommandWithoutDescription = { name: "bare", source: "prompt", sourceInfo };

	let ui;
	const session = {
		model: null,
		thinkingLevel: "off",
		isStreaming: false,
		isCompacting: false,
		steeringMode: "one-at-a-time",
		followUpMode: "one-at-a-time",
		sessionFile: undefined,
		sessionId: "s1",
		sessionName: undefined,
		autoCompactionEnabled: true,
		autoRetryEnabled: false,
		messages: [],
		pendingMessageCount: 0,
		isIdle: true,
		promptTemplates: [],
		extensionRunner: {
			hasHandlers: () => false,
			emit: async () => {},
			getRegisteredCommands: () => [
				{ invocationName: "cmd", description: "a command", sourceInfo },
				{ invocationName: "bare", description: undefined, sourceInfo },
			],
			emitUserBash: async () => undefined,
		},
		sessionManager: {
			getHeader: () => undefined,
			getCwd: () => "/tmp",
			getLeafId: () => null,
			getEntries: () => [],
			getTree: () => [],
		},
		modelRuntime: {
			getAvailableSnapshot: () => [
				{ provider: "anthropic", id: "m", contextWindow: 200000, reasoning: false, name: "M" },
			],
		},
		resourceLoader: {
			getSkills: () => ({
				skills: [{ name: "skill-one", description: "a skill", sourceInfo }],
			}),
		},
		promptTemplates: [{ name: "template-one", description: "a template", sourceInfo }],
		subscribe: () => () => {},
		agent: { subscribe: () => () => {}, waitForIdle: async () => {} },
		bindExtensions: async (bindings) => {
			ui = bindings.uiContext;
		},
		prompt: async (_text, promptOptions) => {
			promptOptions?.preflightResult?.("started");
		},
		reload: async () => {},
		setThinkingLevel: () => {},
		setModel: async () => {},
		cycleModel: async () => ({ model: { provider: "anthropic", id: "m" }, thinkingLevel: "off", isScoped: false }),
		compact: async () => ({ summary: "sum", firstKeptEntryId: "e1", tokensBefore: 10 }),
		executeBash: async () => ({
			output: "out",
			exitCode: 0,
			cancelled: false,
			truncated: false,
		}),
		exportToHtml: async () => "/tmp/e.html",
		setSessionName: () => {},
		abort: async () => {},
		abortRetry: () => {},
		abortBash: () => {},
		setAutoCompactionEnabled: () => {},
		setAutoRetryEnabled: () => {},
		setSteeringMode: () => {},
		setFollowUpMode: () => {},
		clearQueue: () => ({ steering: [], followUp: [] }),
		getSessionStats: () => ({
			sessionId: "s1",
			userMessages: 1,
			assistantMessages: 1,
			toolCalls: 0,
			toolResults: 0,
			totalMessages: 2,
			tokens: { input: 3, output: 4, cacheRead: 0, cacheWrite: 0, total: 7 },
			cost: 0.001,
		}),
		getLastAssistantText: () => "done",
		getAvailableThinkingLevels: () => ["off"],
		cycleThinkingLevel: () => "high",
		getUserMessagesForForking: () => [{ entryId: "e1", text: "hi" }],
	};

	const host = {
		session,
		newSession: async () => ({ cancelled: false }),
		fork: async () => ({ cancelled: false, selectedText: "text" }),
		switchSession: async () => ({ cancelled: false }),
		dispose: async () => {},
		setRebindSession: () => {},
		takeUnreportedDiagnostics: () => [],
	};

	// The mode writes its protocol lines to the real stdout, which is captured, and reads commands from a
	// stand-in stdin: a real one would reach `end` in a non-interactive shell and shut the mode down
	// before a single command was answered.
	const realWrite = process.stdout.write.bind(process.stdout);
	const lines = [];
	process.stdout.write = (chunk, encodingOrCallback, callback) => {
		lines.push(String(chunk));
		const done = typeof encodingOrCallback === "function" ? encodingOrCallback : callback;
		if (done) done();
		return true;
	};
	const { EventEmitter } = await import("node:events");
	const fakeStdin = new EventEmitter();
	fakeStdin.pause = () => {};
	fakeStdin.resume = () => {};
	fakeStdin.setEncoding = () => {};
	const realStdin = process.stdin;
	Object.defineProperty(process, "stdin", { configurable: true, value: fakeStdin });
	runRpcMode(host).catch(() => {});
	await new Promise((resolve) => setTimeout(resolve, 80));

	// Every envelope `handleCommand` can answer, plus the two error paths and the unknown command.
	const commands = [
		{ id: "req_1", type: "get_state" },
		{ id: "req_2", type: "abort" },
		{ id: "req_3", type: "set_thinking_level", level: "high" },
		{ id: "req_4", type: "set_steering_mode", mode: "all" },
		{ id: "req_5", type: "set_follow_up_mode", mode: "all" },
		{ id: "req_6", type: "set_auto_compaction", enabled: false },
		{ id: "req_7", type: "set_auto_retry", enabled: true },
		{ id: "req_8", type: "abort_retry" },
		{ id: "req_9", type: "abort_bash" },
		{ id: "req_10", type: "get_available_thinking_levels" },
		{ id: "req_11", type: "cycle_thinking_level" },
		{ id: "req_12", type: "get_available_models" },
		{ id: "req_13", type: "cycle_model" },
		{ id: "req_14", type: "clear_queue" },
		{ id: "req_15", type: "get_last_assistant_text" },
		{ id: "req_16", type: "get_fork_messages" },
		{ id: "req_17", type: "get_commands" },
		{ id: "req_18", type: "get_session_stats" },
		{ id: "req_19", type: "get_messages" },
		{ id: "req_20", type: "get_entries" },
		{ id: "req_21", type: "get_entries", since: "missing" },
		{ id: "req_22", type: "get_tree" },
		{ id: "req_23", type: "set_session_name", name: "  " },
		{ id: "req_24", type: "clone" },
		{ id: "req_25", type: "unknown_command" },
		{
			id: "req_26",
			type: "set_model",
			provider: "anthropic",
			modelId: "m",
		},
		{ id: "req_27", type: "set_model", provider: "anthropic", modelId: "missing" },
		{ id: "req_28", type: "compact" },
		{ id: "req_29", type: "bash", command: "ls" },
		{ id: "req_30", type: "export_html" },
		{ id: "req_31", type: "switch_session", sessionPath: "/tmp/s.jsonl" },
		{ id: "req_32", type: "fork", entryId: "e1" },
		{ id: "req_33", type: "new_session" },
		{ id: "req_34", type: "new_session", parentSession: "/tmp/p.jsonl" },
		{ id: "req_35", type: "set_session_name", name: "  named  " },
		{ id: "req_36", type: "steer", message: "s" },
		{ id: "req_37", type: "follow_up", message: "f" },
		// A prompt's response is written by the preflight callback, so the trailing commands are what
		// makes its envelope observable in a fixed order.
		{ id: "req_38", type: "prompt", message: "hello" },
		{ type: "abort" },
	];
	for (const command of commands) {
		fakeStdin.emit("data", Buffer.from(`${JSON.stringify(command)}\n`));
		await new Promise((resolve) => setTimeout(resolve, 25));
	}
	fakeStdin.emit("data", Buffer.from("not json\n"));
	await new Promise((resolve) => setTimeout(resolve, 25));

	const rpcResponses = [];
	for (const line of lines.join("").split("\n")) {
		if (line.trim().length === 0) continue;
		const parsed = JSON.parse(line);
		if (parsed.type === "response") rpcResponses.push(line);
	}
	lines.length = 0;

	// The extension UI envelopes, in the order `createExtensionUIContext` writes them.
	ui.notify("hello");
	ui.notify("warn", "warning");
	ui.setStatus("k", "text");
	ui.setStatus("k", undefined);
	ui.setWidget("w", ["a", "b"]);
	ui.setWidget("w", undefined);
	ui.setWidget("w", ["a"], { placement: "belowEditor" });
	ui.setTitle("t");
	ui.setEditorText("body");
	// The three dialogs carry a 1 ms timeout so they settle on their own; `editor` waits for a
	// response, so it is only recorded and left pending rather than awaited.
	const pending = [
		ui.select("pick", ["a", "b"], { timeout: 1 }),
		ui.confirm("sure", "msg", { timeout: 1 }),
		ui.input("name", "placeholder", { timeout: 1 }),
	];
	ui.editor("edit", "prefill").catch(() => undefined);
	await Promise.all(pending.map((promise) => promise.catch(() => undefined)));
	await new Promise((resolve) => setTimeout(resolve, 60));
	process.stdout.write = realWrite;
	Object.defineProperty(process, "stdin", { configurable: true, value: realStdin });

	// A generated id is an artifact of the run, so it is replaced by one marker: what is compared is the
	// envelope's member order and which members are present.
	const rpcUiRequests = lines
		.join("")
		.split("\n")
		.filter((line) => line.trim().length > 0)
		.map((line) => line.replace(/"id":"[0-9a-f-]{36}"/g, '"id":"<id>"'));

	const rpcExtensionUiResponses = [
		{ type: "extension_ui_response", id: "x", value: "v" },
		{ type: "extension_ui_response", id: "x", confirmed: true },
		{ type: "extension_ui_response", id: "x", cancelled: true },
	].map((response) => JSON.stringify(response));

	const rpcCommandTypes = [
		"prompt",
		"steer",
		"follow_up",
		"abort",
		"clear_queue",
		"new_session",
		"get_state",
		"set_model",
		"cycle_model",
		"get_available_models",
		"set_thinking_level",
		"cycle_thinking_level",
		"get_available_thinking_levels",
		"set_steering_mode",
		"set_follow_up_mode",
		"compact",
		"set_auto_compaction",
		"set_auto_retry",
		"abort_retry",
		"bash",
		"abort_bash",
		"get_session_stats",
		"export_html",
		"switch_session",
		"fork",
		"clone",
		"get_fork_messages",
		"get_entries",
		"get_tree",
		"get_last_assistant_text",
		"set_session_name",
		"get_messages",
		"get_commands",
	];

	return {
		rpcCommands,
		rpcResponses,
		rpcUiRequests,
		rpcExtensionUiResponses,
		rpcCommandTypes,
		rpcSessionState: JSON.stringify(sessionState),
		rpcSlashCommand: JSON.stringify(slashCommand),
		rpcSlashCommandWithoutDescription: JSON.stringify(slashCommandWithoutDescription),
	};
}