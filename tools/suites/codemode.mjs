// Golden values for the pi-codemode port.
//
// Loads packages/codemode/src directly (Node 26 strips types) and records what the original does:
// the result of each scripted script (return value, output items, call records, store writes, and
// the error/stack a model reads), the declarations rendered from schemas, and the source-format
// parser's output and messages. Nothing here is hand-written: every expectation is what the
// original produced when this file ran.
//
// The sandbox is `InlineCodemodeSandbox`, the backend that needs no worker thread, with a small
// interrupt budget so a runaway script ends quickly. Results are recorded with durations dropped
// (they vary per run) and `undefined` marked, so the Rust side can assert on them.
//
// Usage: node tools/gen-golden.mjs codemode crates/dpi-codemode/tests/fixtures/codemode.json

import { createHash } from "node:crypto";
import {
	InlineCodemodeSandbox,
	loadQuickJSWasm,
	parseCodemodeSource,
	renderDeclarations,
	renderToolOutputType,
	renderToolSample,
	renderToolSignature,
	schemaToType,
	toCodemodeIdentifier,
	MAX_OUTPUT_CHARS,
	MAX_OUTPUT_ITEMS,
} from "/home/malachi/pi/packages/codemode/src/index.ts";
import { PRELUDE_SOURCE } from "/home/malachi/pi/packages/codemode/src/runtime/prelude-source.ts";

/** Marks `undefined`, which JSON cannot hold and the result shape distinguishes from `null`. */
const UNDEFINED = "<undefined>";

/** Drops the fields that vary per run (durations) and marks `undefined` values. */
function recordValue(value) {
	return value === undefined ? UNDEFINED : value;
}

function recordCalls(calls) {
	return calls.map((call) => ({ name: call.name, status: call.status, hasDuration: call.durationMs >= 0 }));
}

function recordResult(result) {
	const output = result.output;
	const calls = recordCalls(result.calls);
	if (result.ok) {
		return {
			ok: true,
			value: recordValue(result.value),
			output,
			calls,
			storeWrites: result.storeWrites,
		};
	}
	return { ok: false, error: result.error, output, calls };
}

/** The parts of a limit-exceeded result worth recording, without the megabytes of output. */
function recordLimit(result) {
	return {
		ok: result.ok,
		error: result.error,
		outputItems: result.output.length,
		outputChars: result.output.reduce(
			(sum, item) => sum + (item.type === "text" ? item.text.length : item.data.length),
			0,
		),
	};
}

const TOOLS = [
	{ name: "echo", description: "Return the argument", execute: (args) => args },
	{
		name: "add",
		description: "Add two numbers",
		inputSchema: {
			type: "object",
			properties: { a: { type: "number" }, b: { type: "number" } },
			required: ["a", "b"],
		},
		outputSchema: { type: "number" },
		execute: (args) => args.a + args.b,
	},
	{
		name: "boom",
		description: "Always throws",
		execute: () => {
			throw new Error("tool failed");
		},
	},
	{
		name: "later",
		description: "Resolves after a tick",
		// Slow enough that it is still running when a script returns without awaiting it, which is
		// the only way to record `cancelled` deterministically instead of recording a race.
		execute: async () => {
			await new Promise((resolve) => setTimeout(resolve, 30));
			return "later";
		},
	},
	{ name: "my-tool", description: "Dashed", execute: () => "dashed" },
	{ name: "my_tool", description: "Underscored", execute: () => "underscored" },
	{ name: "noargs", execute: () => "noargs" },
	{ name: "hang", description: "Never resolves", execute: () => new Promise(() => {}) },
];

const GLOBALS = [
	{
		name: "models.list",
		description: "List models",
		execute: () => ["a", "b"],
	},
	{
		name: "models.get",
		description: "Get a model",
		execute: (args) => ({ id: args }),
	},
	{
		name: "collect",
		description: "Join every argument",
		spread: true,
		execute: (args) => args.join("|"),
	},
];

/** Scripts whose result, output, calls and error are recorded verbatim. */
const SCRIPTS = [
	// Values and completion
	{ name: "return-object", code: "return { b: 2, a: [1, 'two', null, true] }" },
	{ name: "return-primitive", code: "return 42" },
	{ name: "return-string", code: "return 'hello'" },
	{ name: "return-undefined", code: "return undefined" },
	{ name: "return-nothing", code: "const x = 1" },
	{ name: "return-null", code: "return null" },
	{ name: "return-circular", code: "const a = {}; a.self = a; return a" },
	{ name: "return-bigint", code: "return 10n" },
	{ name: "return-function", code: "return () => 1" },
	{ name: "exit-ends-script", code: "text('before'); exit(); text('after'); return 1" },
	{ name: "exit-with-value", code: "exit(7)" },

	// Tools
	{ name: "tool-returns-args", code: "return await tools.echo({ a: 1, b: [2, 3] })" },
	{ name: "tool-adds", code: "return await tools.add({ a: 2, b: 3 })" },
	{ name: "tool-undefined-and-null-args", code: "return [await tools.noargs(), await tools.echo(null)]" },
	{ name: "tool-unknown", code: "await tools.missing()" },
	{ name: "tool-throws", code: "try { await tools.boom() } catch (error) { return [error instanceof Error, error.message] }" },
	{ name: "tool-throws-uncaught", code: "await tools.boom()" },
	{ name: "tool-parallel", code: "return await Promise.all([tools.later(), tools.echo(1), tools.later()])" },
	{ name: "tool-keys", code: "return Object.keys(tools)" },
	{ name: "tool-hyphen-access", code: "return await tools['my-tool']()" },
	{ name: "tool-normalized-name", code: "return tools.my_tool === tools['my_tool']" },
	{ name: "tool-unawaited-at-return", code: "tools.later(); return 'done'" },
	{ name: "tool-missing-hint", code: "return tools.echp" },
	{ name: "all-tools", code: "return ALL_TOOLS" },
	{ name: "all-tools-frozen", code: "return [Object.isFrozen(ALL_TOOLS), Object.isFrozen(tools)]" },

	// Output
	{ name: "console-formats", code: "console.log('hello', 1, { a: 1 }); console.log('avg', 0 / 0, 1 / 0, -1 / 0, { a: 1 })" },
	{ name: "console-levels", code: "console.info('i'); console.warn('w'); console.error('e'); console.debug('d')" },
	{ name: "text-values", code: "text('a'); text({ json: true }); text(undefined); text(7); text(0 / 0); text(null); text([1, 2])" },
	{ name: "text-stringifies-throwing-to-json", code: "const a = {}; a.self = a; try { text(a) } catch (error) { return error.name + ': ' + error.message }" },
	{
		name: "image-png",
		code: "image('data:image/png;base64,iVBORw0KGgoAAAANSUhEUg=='); return 'ok'",
	},
	{
		name: "image-declared-mime-overridden",
		code: "image({ type: 'image', data: '/9j/4AAQSkZJRg==', mimeType: 'image/png' }); return 'ok'",
	},
	{
		name: "image-image-url-object",
		code: "image({ image_url: 'data:image/gif;base64,R0lGODdhAQABAAAAACw=' }); return 'ok'",
	},
	{
		name: "image-invalid-reasons",
		code: `const cases = ['', 'https://example.com/a.png', 'data:image/png,raw', { type: 'text' }, { type: 'image', data: '' }, 42, 'data:image/png;base64,AAAA!', 'data:image/png;base64,AAAAA', 'data:image/png;base64,AA=A', 'data:image/png;base64,iVBORw0KGgo='.slice(0, 40)];
const reasons = [];
for (const value of cases) { try { image(value); reasons.push('accepted') } catch (error) { reasons.push(error.message) } }
return reasons`,
	},

	// Errors and stacks
	{ name: "throw-typeerror", code: "function f() {\n\tthrow new TypeError('boom')\n}\nf()" },
	{ name: "throw-string", code: "throw 'plain'" },
	{ name: "throw-nan", code: "throw 0 / 0" },
	{ name: "throw-null", code: "throw null" },
	{ name: "throw-custom-error", code: "class MyError extends Error { constructor(message) { super(message); this.name = 'MyError' } }\nthrow new MyError('custom')" },
	{ name: "null-property", code: "const value = null\nreturn value.missing" },
	{ name: "json-parse-error", code: "JSON.parse('{')" },
	{ name: "syntax-error", code: "return (" },
	{ name: "reference-error", code: "return notDefinedAnywhere" },
	{ name: "deep-recursion", code: "let depth = 0\nfunction dive() { depth++; dive() }\ntry { dive() } catch (error) { return [error.name, depth > 1000] }" },
	{ name: "async-rejection", code: "async function f() { throw new Error('async boom') }\nawait f()" },
	{ name: "caught-rejection-line", code: "try {\n\tawait Promise.reject(new Error('rejected'))\n} catch (error) {\n\treturn error.message\n}" },

	// Environment
	{ name: "no-host-globals", code: "return ['process', 'fetch', 'require', 'setTimeout', 'setInterval', 'queueMicrotask', 'Intl', 'WebAssembly'].map((name) => typeof globalThis[name])" },
	{ name: "sloppy-globals", code: "x = 1; var y = 2; return [x, y, typeof arguments]" },
	{ name: "sloppy-with", code: "with ({ a: 1 }) { return a }" },
	{ name: "builtins-frozen", code: "const before = Array.prototype.push; let overridden = false; try { Array.prototype.push = () => {}; overridden = Array.prototype.push !== before } catch { } return [overridden, Object.isFrozen(Array.prototype)]" },
	{ name: "globals-are-read-only", code: "let thrown = false; try { globalThis.Math = 1 } catch { thrown = true } return [thrown, typeof Math]" },
	{ name: "error-subclass-name-assignment", code: "class MyError extends Error { constructor(message) { super(message); this.name = 'MyError' } }\nreturn new MyError('x').name" },

	// Globals
	{ name: "global-namespace", code: "return [await models.list(), await models.get('x')]" },
	{ name: "global-spread", code: "return await collect('a', 'b', 'c')" },
	{ name: "global-unknown-member", code: "return models.missing" },

	// Store
	{ name: "store-roundtrip", code: "store('k', { a: 1 }); return load('k')", store: { k: { seed: true } } },
	{ name: "store-load-is-a-copy", code: "const value = load('k'); value.a = 2; return [load('k'), value]", store: { k: { a: 1 } } },
	{ name: "store-delete", code: "store('k', undefined); return [load('k'), typeof load('k')]", store: { k: 1 } },
	{ name: "store-missing-key", code: "return load('nope')" },
	{ name: "store-non-string-key", code: "try { store(1, 2) } catch (error) { return error.name + ': ' + error.message }" },
	{ name: "store-not-serializable", code: "const a = {}; a.self = a; try { store('k', a) } catch (error) { return error.name + ': ' + error.message }" },
	{ name: "store-value-limit", code: "try { store('k', 'x'.repeat(262144)) } catch (error) { return [error.name, error.message] }" },
	{
		name: "store-total-limit",
		code: "let message; try { for (let i = 0; i < 5; i++) store('k' + i, 'x'.repeat(250000)) } catch (error) { message = [error.name, error.message] } for (let i = 0; i < 5; i++) store('k' + i, undefined); return message",
	},
	{ name: "store-reports-writes", code: "store('a', 1); store('b', 'two'); store('c', undefined)" },

	// Stalling and interruption
	{ name: "stall-forever", code: "await new Promise(() => {})", timeoutMs: Number.POSITIVE_INFINITY },
	{ name: "stall-then-return", code: "const pending = new Promise(() => {}); pending.catch(() => {}); return 'fine'" },
	// The inline backend stops these with its interrupt budget, whose message names the budget; the
	// port stops them with the wall-clock deadline, whose message names the deadline. Both are
	// `kind: "timeout"`, which is what is recorded.
	{ name: "timeout-loop", code: "while (true) {}", timeoutMs: 200, kindOnly: true },
	{ name: "timeout-microtasks", code: "while (true) await null", timeoutMs: 200, kindOnly: true },
	// Waiting on a tool leaves the event loop free, so the deadline itself fires here and the
	// message is the one the port produces too.
	{ name: "timeout-waiting-on-tool", code: "await tools.hang()", timeoutMs: 200 },

	// Abort
	{
		name: "abort-before-start",
		code: "return 1",
		abort: "user cancelled",
	},
	{
		name: "abort-mid-call",
		code: "await tools.hang(); return 'never'",
		abortAfterCall: true,
	},

	// Memory
	{ name: "memory-limit", code: "'x'.repeat(64 << 20)", memoryLimitBytes: 8 << 20 },
];

/** Limit cases where the recorded value is a summary rather than megabytes of output. */
const LIMIT_SCRIPTS = [
	{ name: "output-items-limit", code: "for (;;) text('');" },
	{
		name: "output-chars-limit-text",
		code: "const s = 'x'.repeat(1 << 20); for (;;) { try { text(s) } catch {} }",
	},
	{
		name: "output-chars-limit-console",
		code: "const s = 'x'.repeat(1 << 20); for (;;) { try { console.log(s) } catch {} }",
	},
	{
		name: "output-chars-limit-image",
		code: "const p = 'iVBORw0KGgoA' + 'A'.repeat(1 << 20); for (;;) { try { image('data:image/png;base64,' + p) } catch {} }",
	},
];

/** Schemas for `schemaToType`, recorded as the rendered type. */
const SCHEMAS = [
	{ name: "string", schema: { type: "string" } },
	{ name: "integer", schema: { type: "integer" } },
	{ name: "number", schema: { type: "number" } },
	{ name: "boolean", schema: { type: "boolean" } },
	{ name: "null", schema: { type: "null" } },
	{ name: "array", schema: { type: "array", items: { type: "string" } } },
	{ name: "array-tuple", schema: { type: "array", items: [{ type: "string" }, { type: "number" }] } },
	{ name: "array-no-items", schema: { type: "array" } },
	{ name: "type-union", schema: { type: ["string", "null"] } },
	{ name: "const-string", schema: { const: "a" } },
	{ name: "const-number", schema: { const: 1 } },
	{ name: "enum", schema: { enum: ["a", 1, null] } },
	{ name: "enum-objects", schema: { enum: [{ a: 1 }, "b"] } },
	{ name: "any-of", schema: { anyOf: [{ type: "string" }, { type: "number" }] } },
	{ name: "any-of-unknown", schema: { anyOf: [{ type: "string" }, {}] } },
	{ name: "all-of", schema: { allOf: [{ anyOf: [{ type: "string" }, { type: "number" }] }, { const: 1 }] } },
	{ name: "ref", schema: { $ref: "#/defs/x" } },
	{ name: "true-schema", schema: true },
	{ name: "false-schema", schema: false },
	{
		name: "object-required-optional-sorted",
		schema: {
			type: "object",
			properties: { city: { type: "string" }, "max-lines": { type: "number" } },
			required: ["city"],
			additionalProperties: false,
		},
	},
	{ name: "object-additional", schema: { type: "object", additionalProperties: { type: "number" } } },
	{ name: "object-bare", schema: { type: "object" } },
	{ name: "object-empty-closed", schema: { type: "object", properties: {}, additionalProperties: false } },
	{ name: "object-no-type", schema: { properties: { a: { type: "string" } } } },
	{
		name: "object-description-nested",
		schema: {
			type: "object",
			properties: {
				weather: {
					type: "array",
					description: "look up weather for a given list of locations",
					items: {
						type: "object",
						properties: { location: { type: "string" }, unit: { type: "string", enum: ["c", "f"] } },
						required: ["location"],
					},
				},
			},
			required: ["weather"],
		},
	},
	{
		name: "constraints-as-comments",
		schema: { type: "string", minLength: 1, maxLength: 8, pattern: "^[a-z]+$" },
	},
	{ name: "constraints-nested", schema: { type: "object", properties: { name: { type: "string", maxLength: 8 } }, required: ["name"] } },
	{ name: "description-escaped", schema: { type: "object", description: "a */ b" } },
	{ name: "unknown-keyword", schema: { type: "string", format: "email" } },
	{ name: "big-object-truncated", schema: { type: "object", properties: Object.fromEntries(Array.from({ length: 400 }, (_, index) => [`key${index}`, { type: "string", description: "x".repeat(80) }])), required: [] } },
];

/** Tool declaration cases: one tool per entry, recorded as the rendered declarations. */
const DECLARATION_TOOLS = [
	{ name: "plain", tool: { name: "echo", description: "Echo", execute: () => {} } },
	{
		name: "with-schemas",
		tool: {
			name: "add",
			description: "Add two numbers",
			inputSchema: { type: "object", properties: { a: { type: "number" }, b: { type: "number" } }, required: ["a", "b"] },
			outputSchema: { type: "number" },
			execute: () => {},
		},
	},
	{ name: "name-needs-identifier", tool: { name: "my.tool name", description: "Odd", execute: () => {} } },
	{ name: "description-with-terminator", tool: { name: "x", description: "a */ b", execute: () => {} } },
	{
		name: "globals",
		globals: [
			{ name: "models.list", description: "List models", execute: () => {} },
			{ name: "models.get", description: "Get a model", inputSchema: { type: "string" }, execute: () => {} },
			{ name: "collect", description: "Join", spread: true, inputSchema: { type: "array", items: { type: "string" } }, execute: () => {} },
			{ name: "plainGlobal", description: "No schemas", execute: () => {} },
			{ name: "signed", signature: "(): string", execute: () => {} },
		],
	},
];

/** Source-format cases, including every rejection message. */
const SOURCES = [
	{ name: "plain", input: "return 1" },
	{ name: "options-line", input: "// @options: {\"timeout_ms\": 1000}\nreturn 1" },
	{ name: "options-empty", input: "// @options: {}\nreturn 1" },
	{ name: "options-whitespace", input: "  // @options: {\"max_output_tokens\": 8}\nreturn 1" },
	{ name: "options-only", input: "// @options: {\"timeout_ms\": 5}" },
	{ name: "options-invalid-json", input: "// @options: {timeout_ms: 1}\nreturn 1" },
	{ name: "options-truncated", input: "// @options: {\nreturn 1" },
	{ name: "options-unknown-field", input: "// @options: {\"other\": 1}\nreturn 1" },
	{ name: "options-bad-timeout-zero", input: "// @options: {\"timeout_ms\": 0}\nreturn 1" },
	{ name: "options-bad-timeout-negative", input: "// @options: {\"timeout_ms\": -1}\nreturn 1" },
	{ name: "options-bad-timeout-float", input: "// @options: {\"timeout_ms\": 1.5}\nreturn 1" },
	{ name: "options-bad-timeout-large", input: "// @options: {\"timeout_ms\": 2147483648}\nreturn 1" },
	{ name: "options-timeout-max", input: "// @options: {\"timeout_ms\": 2147483647}\nreturn 1" },
	{ name: "options-bad-tokens-negative", input: "// @options: {\"max_output_tokens\": -1}\nreturn 1" },
	{ name: "options-bad-tokens-float", input: "// @options: {\"max_output_tokens\": 1.5}\nreturn 1" },
	{ name: "options-bad-tokens-unsafe", input: "// @options: {\"max_output_tokens\": 9007199254740992}\nreturn 1" },
	{ name: "options-tokens-zero", input: "// @options: {\"max_output_tokens\": 0}\nreturn 1" },
	{ name: "options-on-second-line", input: "return 1\n// @options: {\"timeout_ms\": 5}" },
	{ name: "options-on-third-line", input: "\n\n// @options: {\"timeout_ms\": 5}" },
	{ name: "options-not-first-char", input: "x // @options: {}\nreturn 1" },
	{ name: "options-crlf", input: "// @options: {\"timeout_ms\": 7}\r\nreturn 1" },
	{ name: "empty", input: "" },
	{ name: "only-whitespace", input: "   \n\t\n" },
	{ name: "bom", input: "\uFEFFreturn 1" },
	{ name: "non-breaking-space-prefix", input: "\u00A0return 1" },
];

export async function generate() {
	const wasm = loadQuickJSWasm();
	const scripts = [];
	for (const entry of SCRIPTS) {
		const options = { timeoutMs: entry.timeoutMs ?? 10_000 };
		if (entry.store !== undefined) options.store = entry.store;
		const sandbox = new InlineCodemodeSandbox({
			wasm,
			interruptBudget: 20_000,
			tools: TOOLS,
			globals: GLOBALS,
			memoryLimitBytes: entry.memoryLimitBytes,
		});
		let aborted = false;
		if (entry.abort !== undefined) {
			const controller = new AbortController();
			controller.abort(new Error(entry.abort));
			options.signal = controller.signal;
			aborted = true;
		}
		try {
			if (entry.abortAfterCall) {
				const controller = new AbortController();
				options.signal = controller.signal;
				const pending = sandbox.execute(entry.code, options);
				// Let the call reach the tool, then abort from outside the execution.
				await new Promise((resolve) => setTimeout(resolve, 50));
				controller.abort();
				scripts.push({ name: entry.name, code: entry.code, record: recordResult(await pending) });
			} else {
				const result = await sandbox.execute(entry.code, options);
				const recorded = {
					name: entry.name,
					code: entry.code,
					timeoutMs: Number.isFinite(options.timeoutMs) ? options.timeoutMs : undefined,
					store: entry.store,
					memoryLimitBytes: entry.memoryLimitBytes,
					record: entry.kindOnly
						? { ok: result.ok, errorKind: result.error?.kind }
						: recordResult(result),
				};
				scripts.push(Object.fromEntries(Object.entries(recorded).filter(([, value]) => value !== undefined)));
			}
		} finally {
			await sandbox.close();
		}
		if (aborted) continue;
	}

	const limits = [];
	for (const entry of LIMIT_SCRIPTS) {
		const sandbox = new InlineCodemodeSandbox({ wasm, interruptBudget: 20_000, tools: TOOLS, globals: GLOBALS });
		try {
			limits.push({
				name: entry.name,
				code: entry.code,
				record: recordLimit(await sandbox.execute(entry.code, { timeoutMs: 30_000 })),
			});
		} finally {
			await sandbox.close();
		}
	}

	const schemas = SCHEMAS.map((entry) => ({ name: entry.name, schema: entry.schema, type: schemaToType(entry.schema) }));

	const declarations = DECLARATION_TOOLS.map((entry) => ({
		name: entry.name,
		rendered: renderDeclarations({ tools: entry.tool ? [entry.tool] : [], globals: entry.globals ?? [] }),
	}));

	const signature = renderToolSignature({
		name: "add",
		inputSchema: { type: "object", properties: { a: { type: "number" } }, required: ["a"] },
		outputSchema: { type: "array", items: { type: "string" } },
	});
	const outputTypes = [
		{ name: "none", type: renderToolOutputType(undefined) },
		{ name: "string", type: renderToolOutputType({ type: "string" }) },
	];
	const sample = renderToolSample({ name: "echo", description: "  Echo the argument  ", inputSchema: { type: "string" } });
	const identifiers = ["echo", "my-tool", "my.tool", "1st", "", "  ", "a b", "雪", "a$b", "_x"].map((name) => ({
		input: name,
		output: toCodemodeIdentifier(name),
	}));

	const sources = SOURCES.map((entry) => {
		try {
			return { name: entry.name, input: entry.input, ...parseCodemodeSource(entry.input) };
		} catch (error) {
			const message = error.message;
			// A JSON syntax complaint embeds the host parser's text, which is V8's here and
			// `serde_json`'s in the port. The prefix says what to fix and is identical; the detail is
			// recorded as "present" rather than as a string the port would have to fabricate.
			const marker = "`timeout_ms`: ";
			const cut = message.indexOf(marker);
			if (cut !== -1) {
				return {
					name: entry.name,
					input: entry.input,
					name_message_prefix: message.slice(0, cut + marker.length),
					json_detail: true,
				};
			}
			return { name: entry.name, input: entry.input, name_message: message, constructor: error.constructor.name };
		}
	});

	return {
		engine: {
			preludeSha256: createHash("sha256").update(PRELUDE_SOURCE, "utf8").digest("hex"),
			preludeLength: PRELUDE_SOURCE.length,
			maxOutputChars: MAX_OUTPUT_CHARS,
			maxOutputItems: MAX_OUTPUT_ITEMS,
		},
		scripts,
		limits,
		schemas,
		declarations,
		signature,
		outputTypes,
		sample,
		identifiers,
		sources,
	};
}
