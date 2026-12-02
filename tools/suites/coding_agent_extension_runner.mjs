// Golden values for `core/extensions/runner.ts`: what the extension runner decides.
//
// Every expectation here was recorded by constructing a real `ExtensionRunner` from
// `packages/coding-agent/src/core/extensions/runner.ts` and driving it with real extensions loaded
// through `loadExtensionFromFactory`, so the values come from the implementation being ported.
//
// The cases are the runner's merge rules, one group per event whose handlers edit rather than only
// observe. Each records the *decision* - which messages survive, in what order, with what role - not
// a rendering, and leaves out anything the run mints (ids, timestamps of the harness).
//
// Usage: node tools/gen-golden.mjs coding_agent_extension_runner \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_extension_runner.json

import { existsSync, mkdtempSync, writeFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";

const REPOSITORY_ROOT = "/home/malachi/pi";

// A source checkout has no `dist/`, so every workspace package resolves to its source entry point. The
// provider catalogues `pi-ai` imports live under `data/` and are gitignored, so those are served an
// empty document.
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

export async function generate() {
	const { ExtensionRunner, emitProjectTrustEvent, emitSessionShutdownEvent } = await import(
		`${REPOSITORY_ROOT}/packages/coding-agent/src/core/extensions/runner.ts`
	);
	const { loadExtensionFromFactory, createExtensionRuntime } = await import(
		`${REPOSITORY_ROOT}/packages/coding-agent/src/core/extensions/loader.ts`
	);
	const { SessionManager } = await import(
		`${REPOSITORY_ROOT}/packages/coding-agent/src/core/session-manager.ts`
	);
	const { createInMemoryModelRegistry } = await import(
		`${REPOSITORY_ROOT}/packages/coding-agent/test/model-runtime-test-utils.ts`
	);
	const { AuthStorage } = await import(`${REPOSITORY_ROOT}/packages/coding-agent/src/core/auth-storage.ts`);

	const modelRegistry = await createInMemoryModelRegistry(AuthStorage.inMemory());
	const sessionManager = SessionManager.inMemory();
	const eventBus = { on: () => () => {}, emit: () => {} };

	/** Loads one extension from a factory, as an inline extension. */
	async function extension(source, path) {
		const runtime = createExtensionRuntime();
		return loadExtensionFromFactory(source, "/work", eventBus, runtime, path);
	}

	/** A runner over `extensions`, with its reported errors collected. */
	function runnerFor(extensions) {
		const runner = new ExtensionRunner(extensions, createExtensionRuntime(), "/work", sessionManager, modelRegistry);
		const errors = [];
		runner.onError((error) => errors.push({ path: error.extensionPath, event: error.event, message: error.error }));
		return { runner, errors };
	}

	/** A user message with text, at a fixed timestamp. */
	function user(text) {
		return { role: "user", content: [{ type: "text", text }], timestamp: 1 };
	}

	/** An assistant message with text. */
	function assistant(text) {
		return { role: "assistant", content: [{ type: "text", text }], timestamp: 1 };
	}

	/** A system message with text and optional tool declarations. */
	function system(text, tools) {
		return tools ? { role: "system", content: text, toolsAdded: tools, timestamp: 1 } : { role: "system", content: text, timestamp: 1 };
	}

	/**
	 * A transcript as the runner reads it: roles, then the text each message contributes.
	 *
	 * Ids, timestamps and `extra` members are left out: they are host state, and a fixture that recorded
	 * them would never compare.
	 */
	function transcript(messages) {
		return messages.map((message) => ({
			role: message.role,
			text: typeof message.content === "string"
				? message.content
				: (message.content ?? []).map((block) => block.text ?? "").join(""),
		}));
	}

	const cases = [];

	// --- message_end ------------------------------------------------------------------------
	//
	// The runner rejects a role change, threads the running message through the handler chain, and
	// reports a throwing handler without stopping the others.

	const messageEndScripts = {
		roleChange: `api.on("message_end", (event) => ({ message: { ...event.message, role: "user" } }));`,
		rewrite: `api.on("message_end", (event) => {
			const blocks = (event.message.content ?? []).map((block) => block.type === "text" ? { ...block, text: block.text.toUpperCase() } : block);
			return { message: { ...event.message, content: blocks } };
		});`,
		observe: `api.on("message_end", () => undefined);`,
		thrower: `api.on("message_end", () => { throw new Error("handler exploded"); });`,
		second: `api.on("message_end", (event) => ({ message: { ...event.message, content: [...event.message.content, { type: "text", text: "added" }] } }));`,
	};
	for (const [name, source] of Object.entries(messageEndScripts)) {
		const { runner, errors } = runnerFor([await extension(new Function("api", source), `/ext/message_end_${name}.ts`)]);
		const returned = await runner.emitMessageEnd({ type: "message_end", message: assistant("hi") });
		cases.push({
			group: "message_end",
			name,
			expected: { returned: returned ? transcript([returned]) : null },
			errors: errors.map((error) => error.message),
		});
	}
	{
		// Two extensions, in load order: the second handler sees the first one's message.
		const { runner, errors } = runnerFor([
			await extension(new Function("api", messageEndScripts.rewrite), "/ext/first.ts"),
			await extension(new Function("api", messageEndScripts.second), "/ext/second.ts"),
		]);
		const returned = await runner.emitMessageEnd({ type: "message_end", message: assistant("hi") });
		cases.push({
			group: "message_end",
			name: "two_extensions_thread_the_message",
			expected: { returned: returned ? transcript([returned]) : null },
			errors: errors.map((error) => error.message),
		});
	}

	// --- tool_result ------------------------------------------------------------------------
	//
	// A partial replacement: `content` swapped without `structuredContent` drops it, and every member a
	// handler left alone keeps the tool's own value.

	const toolResultBase = () => ({
		type: "tool_result",
		toolName: "read",
		toolCallId: "call-1",
		input: { path: "/work/a.txt" },
		content: [{ type: "text", text: "raw" }],
		structuredContent: { lines: 1 },
		isError: false,
		usage: { input: 1, output: 2, cacheRead: 0, cacheWrite: 0, totalTokens: 3, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } },
		details: { kind: "read" },
	});
	const toolResultScripts = {
		contentOnly: `api.on("tool_result", () => ({ content: [{ type: "text", text: "redacted" }] }));`,
		contentWithStructured: `api.on("tool_result", () => ({ content: [{ type: "text", text: "redacted" }], structuredContent: { lines: 0 } }));`,
		detailsOnly: `api.on("tool_result", () => ({ details: { kind: "redacted" } }));`,
		isErrorOnly: `api.on("tool_result", () => ({ isError: true }));`,
		usageOnly: `api.on("tool_result", () => ({ usage: { input: 9, output: 9, cacheRead: 0, cacheWrite: 0, totalTokens: 18, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } } }));`,
		observe: `api.on("tool_result", () => undefined);`,
		thrower: `api.on("tool_result", () => { throw new Error("tool_result exploded"); });`,
		second: `api.on("tool_result", () => ({ details: { kind: "second" } }));`,
	};
	for (const [name, source] of Object.entries(toolResultScripts)) {
		const { runner, errors } = runnerFor([await extension(new Function("api", source), `/ext/tool_result_${name}.ts`)]);
		const returned = await runner.emitToolResult(toolResultBase());
		cases.push({
			group: "tool_result",
			name,
			expected: {
				returned: returned === undefined ? null : {
					content: (returned.content ?? []).map((block) => block.text ?? ""),
					hasStructuredContent: returned.structuredContent !== undefined,
					structuredContent: returned.structuredContent ?? null,
					details: returned.details ?? null,
					isError: returned.isError ?? null,
					usageTotal: returned.usage ? returned.usage.totalTokens : null,
				},
			},
			errors: errors.map((error) => error.message),
		});
	}
	{
		// Two extensions: the second sees the first one's edit, so `details` ends up the second's while
		// `content` stays the first's redaction.
		const { runner, errors } = runnerFor([
			await extension(new Function("api", toolResultScripts.contentOnly), "/ext/first.ts"),
			await extension(new Function("api", toolResultScripts.second), "/ext/second.ts"),
		]);
		const returned = await runner.emitToolResult(toolResultBase());
		cases.push({
			group: "tool_result",
			name: "two_extensions_merge_member_by_member",
			expected: {
				returned: returned === undefined ? null : {
					content: (returned.content ?? []).map((block) => block.text ?? ""),
					hasStructuredContent: returned.structuredContent !== undefined,
					structuredContent: returned.structuredContent ?? null,
					details: returned.details ?? null,
					isError: returned.isError ?? null,
					usageTotal: returned.usage ? returned.usage.totalTokens : null,
				},
			},
			errors: errors.map((error) => error.message),
		});
	}

	// --- context and context_with_system ----------------------------------------------------
	//
	// `context` handlers see the conversation without the system prompt; an unchanged answer keeps every
	// system message in place, a changed one gets the replayed prompt prepended.

	const contextInput = () => [
		system("base prompt", [{ name: "read", description: "reads" }]),
		user("one"),
		system("second prompt"),
		assistant("two"),
	];
	const contextScripts = {
		observe: `api.on("context", () => undefined);`,
		echoReturned: `api.on("context", (event) => ({ messages: event.messages }));`,
		dropFirst: `api.on("context", (event) => ({ messages: event.messages.slice(1) }));`,
		editInPlace: `api.on("context", (event) => { event.messages.push({ role: "user", content: [{ type: "text", text: "pushed" }], timestamp: 1 }); });`,
		thrower: `api.on("context", () => { throw new Error("context exploded"); });`,
	};
	for (const [name, source] of Object.entries(contextScripts)) {
		const { runner, errors } = runnerFor([await extension(new Function("api", source), `/ext/context_${name}.ts`)]);
		const returned = await runner.emitContext(contextInput());
		cases.push({
			group: "context",
			name,
			expected: { messages: transcript(returned) },
			errors: errors.map((error) => error.message),
		});
	}
	{
		const { runner, errors } = runnerFor([
			await extension(new Function("api", contextScripts.dropFirst), "/ext/first.ts"),
			await extension(new Function("api", contextScripts.editInPlace), "/ext/second.ts"),
		]);
		const returned = await runner.emitContext(contextInput());
		cases.push({
			group: "context",
			name: "two_extensions_chain",
			expected: { messages: transcript(returned) },
			errors: errors.map((error) => error.message),
		});
	}
	for (const [name, source] of Object.entries({
		observe: `api.on("context_with_system", () => undefined);`,
		dropLeadingSystem: `api.on("context_with_system", (event) => ({ messages: event.messages.slice(1) }));`,
		replaceHead: `api.on("context_with_system", (event) => ({ messages: [{ role: "system", content: "replaced", timestamp: 1 }, ...event.messages.slice(1)] }));`,
	})) {
		const { runner, errors } = runnerFor([await extension(new Function("api", source), `/ext/context_with_system_${name}.ts`)]);
		const returned = await runner.emitContext(contextInput());
		cases.push({
			group: "context_with_system",
			name,
			expected: { messages: transcript(returned) },
			errors: errors.map((error) => error.message),
		});
	}

	// --- input ------------------------------------------------------------------------------
	//
	// A transform chains, `handled` short-circuits every later handler, and an unchanged text answers
	// `continue`.

	for (const [name, source] of Object.entries({
		observe: `api.on("input", () => undefined);`,
		transform: `api.on("input", (event) => ({ action: "transform", text: event.text.toUpperCase() }));`,
		handled: `api.on("input", () => ({ action: "handled" }));`,
		thrower: `api.on("input", () => { throw new Error("input exploded"); });`,
	})) {
		const { runner, errors } = runnerFor([await extension(new Function("api", source), `/ext/input_${name}.ts`)]);
		const decision = await runner.emitInput("hello", undefined, "interactive", undefined);
		cases.push({
			group: "input",
			name,
			expected: { action: decision.action, text: decision.text ?? null, images: (decision.images ?? []).length },
			errors: errors.map((error) => error.message),
		});
	}
	{
		// A transform, then a `handled`: the short-circuit wins and no text is returned.
		const { runner, errors } = runnerFor([
			await extension(new Function("api", `api.on("input", (event) => ({ action: "transform", text: event.text + "-a" }));`), "/ext/first.ts"),
			await extension(new Function("api", `api.on("input", (event) => event.text === "hello-a" ? { action: "handled" } : undefined);`), "/ext/second.ts"),
		]);
		const decision = await runner.emitInput("hello", undefined, "interactive", undefined);
		cases.push({
			group: "input",
			name: "transform_then_handled",
			expected: { action: decision.action, text: decision.text ?? null, images: (decision.images ?? []).length },
			errors: errors.map((error) => error.message),
		});
	}

	// --- generic emit -----------------------------------------------------------------------

	for (const [name, source] of Object.entries({
		observe: `api.on("before_provider_request", () => undefined);`,
		replace: `api.on("before_provider_request", () => ({ replaced: true }));`,
		thrower: `api.on("before_provider_request", () => { throw new Error("payload exploded"); });`,
	})) {
		const { runner, errors } = runnerFor([await extension(new Function("api", source), `/ext/payload_${name}.ts`)]);
		const payload = await runner.emitBeforeProviderRequest({ original: true });
		cases.push({
			group: "before_provider_request",
			name,
			expected: { payload },
			errors: errors.map((error) => error.message),
		});
	}
	{
		// The last replacement wins, and a later handler that returns nothing leaves it alone.
		const { runner, errors } = runnerFor([
			await extension(new Function("api", `api.on("before_provider_request", () => ({ order: 1 }));`), "/ext/first.ts"),
			await extension(new Function("api", `api.on("before_provider_request", () => undefined);`), "/ext/middle.ts"),
			await extension(new Function("api", `api.on("before_provider_request", () => ({ order: 2 }));`), "/ext/last.ts"),
		]);
		const payload = await runner.emitBeforeProviderRequest({ original: true });
		cases.push({
			group: "before_provider_request",
			name: "last_replacement_wins",
			expected: { payload },
			errors: errors.map((error) => error.message),
		});
	}

	{
		// `resources_discover` accumulates every path, each attributed to its extension.
		const { runner, errors } = runnerFor([
			await extension(new Function("api", `api.on("resources_discover", () => ({ skillPaths: ["/a/skills"], themePaths: ["/a/themes"] }));`), "/ext/a.ts"),
			await extension(new Function("api", `api.on("resources_discover", () => ({ skillPaths: ["/b/skills"], promptPaths: ["/b/prompts"] }));`), "/ext/b.ts"),
		]);
		const paths = await runner.emitResourcesDiscover("/work", "startup");
		cases.push({
			group: "resources_discover",
			name: "two_extensions_accumulate",
			expected: {
				skillPaths: paths.skillPaths,
				promptPaths: paths.promptPaths,
				themePaths: paths.themePaths,
			},
			errors: errors.map((error) => error.message),
		});
	}

	{
		// `session_before_switch` cancels on the first `cancel: true` and reports why.
		const { runner, errors } = runnerFor([
			await extension(new Function("api", `api.on("session_before_switch", () => ({ cancel: false }));`), "/ext/first.ts"),
			await extension(new Function("api", `api.on("session_before_switch", () => ({ cancel: true, reason: "busy" }));`), "/ext/second.ts"),
			await extension(new Function("api", `api.on("session_before_switch", () => ({ cancel: true, reason: "never reached" }));`), "/ext/third.ts"),
		]);
		const result = await runner.emit({ type: "session_before_switch", reason: "new", targetSessionFile: "/work/s.jsonl" });
		cases.push({
			group: "session_before_switch",
			name: "first_cancellation_wins",
			expected: { cancel: result.cancel ?? false, reason: result.reason ?? null },
			errors: errors.map((error) => error.message),
		});
	}

	{
		// `cache_warming_decision`: the event's own action unless a handler overrides it; the last one wins.
		const { runner, errors } = runnerFor([
			await extension(new Function("api", `api.on("cache_warming_decision", () => ({ action: "warm" }));`), "/ext/first.ts"),
			await extension(new Function("api", `api.on("cache_warming_decision", () => ({ action: "stop" }));`), "/ext/second.ts"),
		]);
		const action = await runner.emitCacheWarmingDecision({ type: "cache_warming_decision", action: "skip" });
		cases.push({
			group: "cache_warming_decision",
			name: "last_override_wins",
			expected: { action },
			errors: errors.map((error) => error.message),
		});
	}

	// --- before_agent_start -----------------------------------------------------------------

	{
		// A handler's `systemPrompt` becomes the next handler's prompt, and its message is collected.
		// The forced text is a marker rather than a rendering, so the case pins the chaining rule and not
		// the prompt builder, which `coding_agent_prompt` records separately.
		const { runner, errors } = runnerFor([
			await extension(new Function("api", `api.on("before_agent_start", () => ({ systemPrompt: "FORCED-PROMPT" }));`), "/ext/first.ts"),
			await extension(new Function("api", `api.on("before_agent_start", (event) => ({
				message: { customType: "note", content: "second saw: " + event.systemPrompt, display: true },
				systemPrompt: event.systemPrompt + "+second",
			}));`), "/ext/second.ts"),
			await extension(new Function("api", `api.on("before_agent_start", (event) => ({
				message: { customType: "third", content: "third saw: " + event.systemPrompt, display: false },
			}));`), "/ext/third.ts"),
		]);
		const result = await runner.emitBeforeAgentStart(
			{ messageType: "user", prompt: "hello", images: [] },
			{ cwd: "/work", customPrompt: "base" },
		);
		cases.push({
			group: "before_agent_start",
			name: "prompt_chains_and_messages_accumulate",
			expected: {
				forcedSystemPrompt: result.systemPromptOptions.forceSystemPrompt ?? null,
				messageCount: result.messages.length,
				messages: result.messages.map((message) => ({ customType: message.customType, content: message.content, display: message.display })),
			},
			errors: errors.map((error) => error.message),
		});
	}
	{
		// A handler that returns nothing contributes nothing, and the run keeps the options it was given.
		const { runner, errors } = runnerFor([
			await extension(new Function("api", `api.on("before_agent_start", () => undefined);`), "/ext/observe.ts"),
		]);
		const result = await runner.emitBeforeAgentStart(
			{ messageType: "custom", message: { customType: "seed", content: "seeded", display: true } },
			{ cwd: "/work" },
		);
		cases.push({
			group: "before_agent_start",
			name: "an_observing_handler_contributes_nothing",
			expected: {
				forcedSystemPrompt: result.systemPromptOptions.forceSystemPrompt ?? null,
				messageCount: result.messages.length,
				selectedTools: result.systemPromptOptions.selectedTools,
			},
			errors: errors.map((error) => error.message),
		});
	}

	// --- boundary events --------------------------------------------------------------------
	//
	// `turn_end` and `agent_before_settle` are handed the drafts applied so far and the preview those
	// drafts would produce, and each handler's answer replaces the running state.

	{
		const seen = [];
		const buildContext = (entries) => {
			seen.push(entries.length);
			return { contextEntries: [], contextMessages: [], llmMessages: [], pendingMessages: [], canContinue: entries.length === 0 };
		};
		const { runner, errors } = runnerFor([
			await extension(new Function("api", `api.on("turn_end", (event) => {
				return { entries: [{ type: "custom", customType: "note", data: { sawEntries: event.entries.length, sawContinue: event.continue, canContinue: event.context.canContinue } }], continue: true };
			});`), "/ext/first.ts"),
			await extension(new Function("api", `api.on("turn_end", (event) => {
				return { entries: [...event.entries, { type: "custom", customType: "second", data: { sawEntries: event.entries.length, sawContinue: event.continue, canContinue: event.context.canContinue } }] };
			});`), "/ext/second.ts"),
		]);
		const result = await runner.emitBoundary({ type: "turn_end", outcome: "completed" }, buildContext);
		cases.push({
			group: "boundary",
			name: "drafts_and_continue_thread_through_handlers",
			expected: {
				drafts: result.entries.map((entry) => ({ type: entry.type, customType: entry.customType, data: entry.data })),
				continue: result.continue,
				valid: result.valid,
				// The preview is rebuilt after each handler, so the first handler sees the empty draft list
				// and the second one sees the one draft the first appended.
				previewCalls: seen,
			},
			errors: errors.map((error) => error.message),
		});
	}
	{
		// A preview that throws on a rebuild makes the dispatch invalid: the drafts are discarded and
		// `continue` is false. The first build is outside the guard - a context that cannot be built at all
		// is the caller's failure and propagates - so this preview answers once and then refuses.
		let builds = 0;
		const buildContext = () => {
			builds += 1;
			if (builds > 1) throw new Error("the preview could not be built");
			return { contextEntries: [], contextMessages: [], llmMessages: [], pendingMessages: [], canContinue: true };
		};
		const { runner, errors } = runnerFor([
			await extension(new Function("api", `api.on("agent_before_settle", () => ({ entries: [{ type: "custom", customType: "note" }], continue: true }));`), "/ext/first.ts"),
		]);
		const result = await runner.emitBoundary({ type: "agent_before_settle", outcome: "completed" }, buildContext);
		cases.push({
			group: "boundary",
			name: "an_invalid_preview_discards_the_drafts",
			expected: { draftCount: result.entries.length, continue: result.continue, valid: result.valid },
			errors: errors.map((error) => error.message),
		});
	}

	// --- project_trust and shutdown ---------------------------------------------------------

	{
		// `undecided` falls through; the first yes/no wins; a throwing handler is reported.
		const extensions = [
			await extension(new Function("api", `api.on("project_trust", () => ({ trusted: "undecided" }));`), "/ext/undecided.ts"),
			await extension(new Function("api", `api.on("project_trust", () => { throw new Error("trust exploded"); });`), "/ext/thrower.ts"),
			await extension(new Function("api", `api.on("project_trust", () => ({ trusted: "no", remember: true }));`), "/ext/decided.ts"),
			await extension(new Function("api", `api.on("project_trust", () => ({ trusted: "yes" }));`), "/ext/never.ts"),
		];
		const result = await emitProjectTrustEvent(
			{ extensions, errors: [], warnings: [] },
			{ type: "project_trust", cwd: "/work" },
			{ cwd: "/work", mode: "print", hasUI: false },
		);
		cases.push({
			group: "project_trust",
			name: "undecided_falls_through_and_the_first_decision_wins",
			expected: {
				trusted: result.result ? result.result.trusted : null,
				remember: result.result ? (result.result.remember ?? false) : false,
				errors: result.errors.map((error) => error.error),
			},
			errors: [],
		});
	}
	{
		const extensions = [
			await extension(new Function("api", `api.on("session_shutdown", () => undefined);`), "/ext/shutdown.ts"),
		];
		const { runner } = runnerFor(extensions);
		const withHandler = await emitSessionShutdownEvent(runner, { type: "session_shutdown", byExtension: false });
		const emptyRunner = runnerFor([]);
		const withoutHandler = await emitSessionShutdownEvent(emptyRunner.runner, { type: "session_shutdown", byExtension: false });
		cases.push({
			group: "session_shutdown",
			name: "reports_whether_any_handler_ran",
			expected: { withHandler, withoutHandler },
			errors: [],
		});
	}

	// --- command invocation names -----------------------------------------------------------
	//
	// Two extensions registering the same command name produce `name:1` and `name:2`.

	const commandScript = (name) => new Function("api", `api.registerCommand(${JSON.stringify(name)}, { description: ${JSON.stringify(name + " command")}, handler: function () {} });`);
	{
		const { runner, errors } = runnerFor([
			await extension(commandScript("shared"), "/ext/first.ts"),
			await extension(commandScript("shared"), "/ext/second.ts"),
			await extension(commandScript("alone"), "/ext/third.ts"),
		]);
		const commands = runner.getRegisteredCommands();
		cases.push({
			group: "registered_commands",
			name: "duplicate_names_are_suffixed",
			expected: {
				invocationNames: commands.map((command) => command.invocationName),
				names: commands.map((command) => command.name),
			},
			errors: errors.map((error) => error.message),
		});
	}

	return { cases };
}
