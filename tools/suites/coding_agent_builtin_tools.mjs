// Golden values for the built-in tool definitions and their execution.
//
// The suite imports the real `core/tools/{bash,read,write,edit,tool-definition-wrapper}.ts` and records
// what they return. The tool modules reach the TUI only through their renderers, which the port replaces
// with a trait object, so what this records is exactly the part the port has to match: the metadata the
// model sees, the schemas, `prepareEditArguments`'s repairs, and the results of running each tool against
// real files.
//
// Groups:
//
//   1. `definitions` - name, label, description, prompt snippet, guidelines, parameter and output
//      schemas, constrained sampling and render shell, for each tool.
//   2. `prepareEditArguments` - the three argument shapes that are repaired and the one that is not.
//   3. `wrapToolDefinition` - the members the wrapper copies from a definition onto an `AgentTool`.
//   4. `read` - the text path: whole file, offset, limit, both, a range past the end, an output that
//      truncates by lines and by bytes, a first line over the byte limit, and a BOM.
//   5. `write` - a new file, a nested directory, an overwrite, and the message.
//   6. `edit` - a successful edit's message and details, and each error the tool reports.
//   7. `bash` - exit 0, a non-zero exit, stderr merged into stdout, a timeout, a missing working
//      directory, and an invalid timeout.
//
// The image path of `read` is not here: it needs real image files and a model profile, so it lives in
// `tools/suites/coding_agent_images.mjs`, whose `readToolCases` runs `read.ts` against PNG, JPEG and
// BMP files and records the blocks, notes and details it replies with.

import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const SRC = "/home/malachi/pi/packages/coding-agent/src";

/** The temp directory every case ran in, replaced so a recorded answer does not embed it. */
let ROOT = "";

function record(value) {
	return JSON.stringify(value)
		.split(ROOT)
		.join("<cwd>")
		// A bash truncation saves its full output to a random temp file; the name is not the
		// behaviour, so it is recorded as a placeholder.
		.replace(/pi-bash-[A-Za-z0-9]+\.[A-Za-z0-9]+/g, "<tempfile>");
}

function caseOf(name, input, expected) {
	return { name, input, expected: record(expected) };
}

/** A call that may throw: the value, or the message. */
async function attempt(run) {
	try {
		return { ok: true, value: await run() };
	} catch (error) {
		return { ok: false, error: error instanceof Error ? error.message : String(error) };
	}
}

/** The parts of a `ToolResult` this suite compares. */
function resultShape(result) {
	const text = result.content
		.map((block) => (block.type === "text" ? block.text : `[${block.type}]`))
		.join("");
	return {
		text,
		blockTypes: result.content.map((block) => block.type),
		isError: result.isError ?? false,
		details: result.details ?? null,
		structuredContent: result.structuredContent ?? null,
	};
}

function definitionShape(definition) {
	return {
		name: definition.name,
		label: definition.label,
		description: definition.description,
		promptSnippet: definition.promptSnippet ?? null,
		promptGuidelines: definition.promptGuidelines ?? null,
		parameters: definition.parameters,
		outputSchema: definition.outputSchema ?? null,
		constrainedSampling: definition.constrainedSampling ?? null,
		renderShell: definition.renderShell ?? null,
		hasPrepareArguments: typeof definition.prepareArguments === "function",
	};
}

export async function generate() {
	const bash = await import(`${SRC}/core/tools/bash.ts`);
	const read = await import(`${SRC}/core/tools/read.ts`);
	const write = await import(`${SRC}/core/tools/write.ts`);
	const edit = await import(`${SRC}/core/tools/edit.ts`);
	const wrapper = await import(`${SRC}/core/tools/tool-definition-wrapper.ts`);

	const root = mkdtempSync(join(tmpdir(), "pi-builtin-tools-"));
	ROOT = root;
	let CAPTURED;
	const SPAWN_KEYS = ["PI_SESSION_ID", "PI_SESSION_FILE", "PI_PROVIDER", "PI_MODEL", "PI_REASONING_LEVEL"];
	const cwd = root;
	// Relative paths, so the recorded answers do not embed a random directory.
	const file = (name) => join(root, name);

	try {
		// 1. The definitions, with no operations overridden.
		const definitions = [];
		const bashDefinition = bash.createBashToolDefinition(cwd);
		const readDefinition = read.createReadToolDefinition(cwd);
		const writeDefinition = write.createWriteToolDefinition(cwd);
		const editDefinition = edit.createEditToolDefinition(cwd);
		for (const [name, definition] of [
			["bash", bashDefinition],
			["read", readDefinition],
			["write", writeDefinition],
			["edit", editDefinition],
		]) {
			definitions.push(caseOf(name, {}, definitionShape(definition)));
		}

		// The system prompt contributions, which the session reads off the tool modules.
		definitions.push(
			caseOf("contributions", {}, {
				bash: bash.bashToolSystemPromptContribution,
				read: read.readToolSystemPromptContribution,
				write: write.writeToolSystemPromptContribution,
				edit: edit.editToolSystemPromptContribution,
			}),
		);

		// 2. `prepareEditArguments`, called through the definition's own member.
		const prepare = editDefinition.prepareArguments;
		const prepareCases = [];
		const prepareInputs = [
			["array", { path: "f.txt", edits: [{ oldText: "a", newText: "b" }] }],
			["json-string-array", { path: "f.txt", edits: '[{"oldText":"a","newText":"b"}]' }],
			["json-string-object", { path: "f.txt", edits: '{"oldText":"a","newText":"b"}' }],
			["single-object", { path: "f.txt", edits: { oldText: "a", newText: "b" } }],
			["legacy", { path: "f.txt", oldText: "a", newText: "b" }],
			["legacy-plus-edits", { path: "f.txt", edits: [{ oldText: "x", newText: "y" }], oldText: "a", newText: "b" }],
			["invalid-json", { path: "f.txt", edits: "not json" }],
			["nothing-to-do", { path: "f.txt", edits: [] }],
		];
		for (const [name, input] of prepareInputs) {
			prepareCases.push(caseOf(name, { input }, await attempt(() => prepare(input))));
		}

		// 3. `wrapToolDefinition`: the members it copies.
		const wrapped = wrapper.wrapToolDefinition(editDefinition);
		const wrappedShape = {
			name: wrapped.name,
			label: wrapped.label,
			description: wrapped.description,
			parameters: wrapped.parameters,
			outputSchema: wrapped.outputSchema ?? null,
			constrainedSampling: wrapped.constrainedSampling ?? null,
			hasPrepareArguments: typeof wrapped.prepareArguments === "function",
			executionMode: wrapped.executionMode ?? null,
		};

		// 4. `read`, over real files.
		writeFileSync(file("plain.txt"), "one\ntwo\nthree\n");
		writeFileSync(file("bom.txt"), "\uFEFFfirst\nsecond\n");
		writeFileSync(file("crlf.txt"), "a\r\nb\r\nc\r\n");
		const manyLines = Array.from({ length: 2500 }, (_, index) => `line ${index}`).join("\n") + "\n";
		writeFileSync(file("many.txt"), manyLines);
		const longLine = "x".repeat(60 * 1024);
		writeFileSync(file("long.txt"), `${longLine}\nsecond\n`);
		writeFileSync(file("wide.txt"), `${"y".repeat(120)}\n`.repeat(400));
		writeFileSync(file("emoji.txt"), "a\u{1F600}b\nc\u{201C}d\ne\n");
		writeFileSync(file("short.txt"), "x\ny\nz\nw\n");
		writeFileSync(file("nonl.txt"), "no trailing newline");

		const readTool = read.createReadToolDefinition(cwd);
		const readCases = [];
		const readInputs = [
			["whole", { path: "plain.txt" }],
			["offset", { path: "plain.txt", offset: 2 }],
			["limit", { path: "plain.txt", limit: 2 }],
			["offset-and-limit", { path: "plain.txt", offset: 2, limit: 1 }],
			["limit-past-end", { path: "plain.txt", limit: 10 }],
			["offset-past-end", { path: "plain.txt", offset: 99 }],
			["offset-zero", { path: "plain.txt", offset: 0 }],
			["bom", { path: "bom.txt" }],
			["crlf", { path: "crlf.txt" }],
			["missing", { path: "absent.txt" }],
			["lines-truncated", { path: "many.txt" }],
			["lines-truncated-with-offset", { path: "many.txt", offset: 2490 }],
			["first-line-too-long", { path: "long.txt" }],
			["bytes-truncated", { path: "wide.txt" }],
			// The ranges that are not streamable, so they go through the buffer selector, whose
			// `Array.prototype.slice` gives them a meaning.
			["negative-limit", { path: "short.txt", limit: -1 }],
			["negative-limit-with-offset", { path: "short.txt", offset: 2, limit: -1 }],
			["fractional-limit", { path: "short.txt", limit: 2.7 }],
			["fractional-offset", { path: "short.txt", offset: 1.5, limit: 2 }],
			["emoji-whole", { path: "emoji.txt" }],
			["emoji-offset", { path: "emoji.txt", offset: 2 }],
			["emoji-limit", { path: "emoji.txt", limit: 2 }],
			["no-trailing-newline", { path: "nonl.txt" }],
		];
		for (const [name, input] of readInputs) {
			readCases.push(
				caseOf(name, { input }, await attempt(async () => resultShape(await readTool.execute("c1", input)))),
			);
		}

		// 5. `write`.
		const writeTool = write.createWriteToolDefinition(cwd);
		const writeCases = [];
		writeCases.push(
			caseOf(
				"new-file",
				{ path: "out/new.txt", content: "hello\n" },
				await attempt(async () => {
					const result = await writeTool.execute("c1", { path: "out/new.txt", content: "hello\n" });
					return { ...resultShape(result), content: readFileSync(file("out/new.txt"), "utf-8") };
				}),
			),
		);
		writeCases.push(
			caseOf(
				"overwrite",
				{ path: "plain.txt", content: "replaced" },
				await attempt(async () => {
					const result = await writeTool.execute("c1", { path: "plain.txt", content: "replaced" });
					writeFileSync(file("plain.txt"), "one\ntwo\nthree\n");
					return { ...resultShape(result), content: "replaced" };
				}),
			),
		);

		// 6. `edit`.
		const editTool = edit.createEditToolDefinition(cwd);
		const editCases = [];
		const editInputs = [
			["simple", "one\ntwo\nthree\n", [{ oldText: "two", newText: "TWO" }]],
			["two-edits", "a\nb\nc\nd\n", [{ oldText: "a", newText: "A" }, { oldText: "d", newText: "D" }]],
			["crlf-file", "a\r\nb\r\nc\r\n", [{ oldText: "b", newText: "B1\nB2" }]],
			["bom-file", "\uFEFFx\ny\n", [{ oldText: "y", newText: "Y" }]],
			["not-found", "one\n", [{ oldText: "zzz", newText: "y" }]],
			["duplicate", "x\nx\n", [{ oldText: "x", newText: "y" }]],
			["overlap", "abcdef\n", [{ oldText: "abc", newText: "1" }, { oldText: "cde", newText: "2" }]],
			["empty-old", "x\n", [{ oldText: "", newText: "y" }]],
			["no-edits", "x\n", []],
			["missing-file", null, [{ oldText: "a", newText: "b" }]],
			["fuzzy-trailing-space", "const x = 1;   \nnext\n", [{ oldText: "const x = 1;\nnext", newText: "const y = 1;\nnext" }]],
			["fuzzy-quotes", "say \u201Chi\u201D\nend\n", [{ oldText: 'say "hi"', newText: "say hello" }]],
			["crlf-two-edits", "a\r\nb\r\nc\r\nd\r\n", [{ oldText: "a", newText: "A" }, { oldText: "d", newText: "D" }]],
			["emoji", "a\u{1F600}b\nc\n", [{ oldText: "b", newText: "B" }]],
			["mac-line-endings", "a\rb\rc", [{ oldText: "b", newText: "B1\nB2" }]],
			["insert-at-eof", "one\ntwo", [{ oldText: "two", newText: "two\nthree" }]],
			["delete-all-lines", "only\n", [{ oldText: "only\n", newText: "" }]],
		];
		for (const [name, content, edits] of editInputs) {
			const target = name === "missing-file" ? "absent.txt" : `${name}.txt`;
			if (content !== null) writeFileSync(file(target), content);
			const outcome = await attempt(async () => {
				const result = await editTool.execute("c1", { path: target, edits });
				// The file after the edit is part of the behaviour, so it is recorded with the result.
				return { ...resultShape(result), content: readFileSync(file(target), "utf-8") };
			});
			editCases.push(caseOf(name, { path: target, edits }, outcome));
		}
		// The legacy and string argument shapes, through the definition the wrapper built.
		const editToolWithPrepare = wrapper.wrapToolDefinition(editTool);
		for (const [name, raw] of [
			["json-string", { path: "shape.txt", edits: '[{"oldText":"a","newText":"A"}]' }],
			["legacy", { path: "shape.txt", oldText: "a", newText: "A" }],
		]) {
			writeFileSync(file("shape.txt"), "a\nb\n");
			const prepared = editToolWithPrepare.prepareArguments(raw);
			const outcome = await attempt(async () => {
				const result = await editToolWithPrepare.execute("c1", prepared);
				return { ...resultShape(result), content: readFileSync(file("shape.txt"), "utf-8") };
			});
			editCases.push(caseOf(`args-${name}`, { raw }, { prepared, outcome }));
		}

		// 7. `bash`. The commands are the same shell the port runs.
		const bashTool = bash.createBashToolDefinition(cwd);
		const bashCases = [];
		const bashInputs = [
			["exit-zero", { command: "printf 'hello\\n'" }],
			["non-zero", { command: "printf 'out\\n'; printf 'err\\n' >&2; exit 3" }],
			["stderr-only", { command: "printf 'only stderr\\n' >&2" }],
			["empty", { command: "true" }],
			["contains-newlines", { command: "printf 'a\\nb\\nc\\n'" }],
			["invalid-timeout-zero", { command: "true", timeout: 0 }],
			["invalid-timeout-negative", { command: "true", timeout: -1 }],
			["invalid-timeout-huge", { command: "true", timeout: 99_999_999 }],
			["timeout", { command: "sleep 5", timeout: 0.2 }],
			["truncated-by-lines", { command: "seq 1 2500" }],
			["truncated-by-bytes", { command: "yes yyyyyyyyyyyyyyyyyyyyyyyyyyyyyy | head -n 4000" }],
		];
		for (const [name, input] of bashInputs) {
			const outcome = await attempt(async () => {
				const result = await bashTool.execute("c1", input);
				// The wall time is measured, so it is recorded only as "a number".
				const structured = result.structuredContent
					? {
							...result.structuredContent,
							wall_time_seconds: typeof result.structuredContent.wall_time_seconds === "number",
							full_output_path: undefined,
						}
					: null;
				const shape = resultShape(result);
				return { ...shape, details: shape.details, structuredContent: structured };
			});
			bashCases.push(caseOf(name, input, outcome));
		}
		// A command with no working directory.
		bashCases.push(
			caseOf(
				"missing-cwd",
				{ command: "true" },
				await attempt(async () => {
					const tool = bash.createBashToolDefinition(join(root, "nowhere"));
					return resultShape(await tool.execute("c1", { command: "true" }));
				}),
			),
		);

		// 5. `resolveSpawnContext`: the `PI_*` environment variables. Recorded through a spawn
		// hook, which is the only place the resolved environment is observable without running a
		// command - so the assertion is on the exact map the original handed the hook.
		const envDefinition = bash.createBashToolDefinition(cwd, {
			spawnHook: (context) => {
				CAPTURED = context;
				return context;
			},
		});
		const captureWith = async (input, ctx) => {
			CAPTURED = undefined;
			try {
				await envDefinition.execute("e1", input, undefined, undefined, ctx);
			} catch {
				// A bash call needs a real shell; the hook has already seen the environment by then.
			}
			if (!CAPTURED) throw new Error("the spawn hook was not called");
			// Only the `PI_*` variables: the rest of the map is the host's shell environment, which a
			// test machine and a Rust port would not share even if both were correct.
			const env = {};
			for (const key of SPAWN_KEYS) if (key in CAPTURED.env) env[key] = CAPTURED.env[key];
			return {
				env,
				command: CAPTURED.command,
				cwd: CAPTURED.cwd,
			};
		};
		const fullContext = {
			cwd,
			mode: "print",
			hasUI: false,
			thinkingLevel: "high",
			sessionManager: {
				getSessionId: () => "session-abc",
				getSessionFile: () => "/tmp/session-abc.jsonl",
			},
			model: { provider: "anthropic", id: "claude-opus-4-7" },
		};
		const spawnEnvironment = [
			caseOf("full", {}, await captureWith({ command: "true" }, fullContext)),
			caseOf("no-session-file", {}, await captureWith({ command: "true" }, {
				...fullContext,
				sessionManager: { getSessionId: () => "session-abc", getSessionFile: () => undefined },
			})),
			caseOf("no-model", {}, await captureWith({ command: "true" }, {
				...fullContext,
				model: undefined,
			})),
			caseOf("no-context", {}, await captureWith({ command: "true" }, undefined)),
			// A stale value in the parent's environment must never reach the command.
			caseOf("stale-cleared", {}, await (async () => {
				const saved = {
					PI_SESSION_ID: process.env.PI_SESSION_ID,
					PI_PROVIDER: process.env.PI_PROVIDER,
				};
				process.env.PI_SESSION_ID = "stale";
				process.env.PI_PROVIDER = "stale";
				try {
					return await captureWith({ command: "true" }, undefined);
				} finally {
					for (const [key, value] of Object.entries(saved)) {
						if (value === undefined) delete process.env[key];
						else process.env[key] = value;
					}
				}
			})()),
		];

		return {
			definitions,
			spawnEnvironment,
			prepareEditArguments: prepareCases,
			wrapToolDefinition: [caseOf("edit", {}, wrappedShape)],
			read: readCases,
			write: writeCases,
			edit: editCases,
			bash: bashCases,
		};
	} finally {
		rmSync(root, { recursive: true, force: true });
	}
}
