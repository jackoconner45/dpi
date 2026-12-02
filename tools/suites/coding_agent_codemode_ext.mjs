// Golden values for the bundled `codemode` extension.
//
// Three things are recorded from the real TypeScript, each by running it rather than by reading it:
//
//   1. `descriptions` - `createCodemodeDescription` over tool sets that differ in namespaces, exposure,
//      guidelines and the inline budget. That function *is* the model-facing contract of the tool: it
//      decides which tools a script is told about, in which order, and with which declaration.
//   2. `executions` - `executeCodemode` driving the real `pi-codemode` sandbox with a script that calls
//      a tool and returns a value. The wall time and the calls' durations are normalized, because both
//      measure the machine; everything else is byte-for-byte what the original produced, including the
//      "==> text N/M <==" numbering and what a nested call resolves to.
//   3. `renderer` - `codemodeRenderers.renderResult` rendered through `pi-tui` at a fixed width with a
//      theme whose every token is a literal colour, so the lines are comparable.
//
// The call renderer is *not* recorded: its script preview goes through `highlightCode`, which needs
// `highlight.js`, and the Rust port has no highlighting (see `core/tools/renderers/index.rs`). That gap
// is stated in the port's report instead of being papered over with a fixture that would not match.
//
// Usage: node --experimental-strip-types tools/suites/coding_agent_codemode_ext.mjs
//   (the suite is not registered in tools/gen-golden.mjs; run it as a module and redirect stdout)
//   node tools/suites/coding_agent_codemode_ext.mjs > crates/dpi-coding-agent/tests/fixtures/coding_agent_codemode_ext.json

const SRC = "/home/malachi/pi/packages/coding-agent/src";

const WALL_TIME = /Wall time [\d.]+ seconds/;

/** A script's result with the two machine-dependent numbers replaced. */
function normalized(result) {
	const content = result.content.map((block) =>
		block.type === "text" ? { type: "text", text: block.text.replace(WALL_TIME, "Wall time <n> seconds") } : block,
	);
	const details = result.details
		? {
				...result.details,
				calls: (result.details.calls ?? []).map((call) => {
					const { durationMs, ...rest } = call;
					return rest;
				}),
			}
		: null;
	const shaped = { content, details };
	if (result.isError) shaped.isError = true;
	if (result.usage) shaped.usage = result.usage;
	return shaped;
}

/**
 * An object as ordered entries. A fixture is parsed by `serde_json`, whose object map is sorted in this
 * workspace, so a plain JSON object would lose the property order a rendered declaration depends on.
 */
function ordered(value) {
	if (Array.isArray(value)) return value.map(ordered);
	if (value && typeof value === "object") {
		return { __entries: Object.entries(value).map(([key, entry]) => [key, ordered(entry)]) };
	}
	return value;
}

/** A `ToolDefinition`-shaped tool as a script sees it. An `AgentTool` is the same object here. */
function tool(name, description, parameters = { type: "object", properties: {} }, extra = {}) {
	return { name, description, parameters, execute: async () => ({ content: [] }), ...extra };
}

/** The theme every renderer case uses: every token a literal colour, so nothing reads the terminal. */
async function fixedTheme(themeModule) {
	const { THEME_TOKENS } = await import(`${SRC}/modes/interactive/theme/theme-tokens.ts`);
	const palette = ["#ff0000", "#00ff00", "#0000ff", "#ffff00", "#ff00ff", "#00ffff", "#ffffff", "#808080"];
	const colors = {};
	for (const [index, name] of Object.keys(THEME_TOKENS).entries()) {
		colors[name] = palette[index % palette.length];
	}
	return { colors, theme: new themeModule.Theme(colors, colors, "truecolor") };
}

export async function generate() {
	const toolModule = await import(`${SRC}/extensions/codemode/tool.ts`);
	const executeModule = await import(`${SRC}/extensions/codemode/execute.ts`);
	const rendererModule = await import(`${SRC}/extensions/codemode/renderer.ts`);
	const themeModule = await import(`${SRC}/modes/interactive/theme/theme.ts`);
	const configModule = await import(`${SRC}/config.ts`);

	const docsPath = `${configModule.getDocsPath()}/codemode.md`;

	// 1. Descriptions.
	const mcpNamespace = {
		name: "mcp__docs",
		description: "Documentation tools",
		instructions: "Search first.",
	};
	const guidelines = new Map([["read", ["Read before editing.", "  "]]]);
	const descriptionCases = [];
	const descriptionInputs = [
		{ name: "empty", tools: [], options: {} },
		{ name: "models", tools: [], options: { models: true } },
		{ name: "one-tool", tools: [tool("read", "Read a file")], options: {} },
		{
			name: "guidelines",
			tools: [tool("read", "Read a file")],
			options: { guidelines },
		},
		{
			name: "namespaced",
			tools: [tool("mcp__docs__search", "Search the docs"), tool("read", "Read a file")],
			options: { namespaces: new Map([["mcp__docs__search", mcpNamespace]]) },
		},
		{
			name: "deferred",
			tools: [tool("read", "Read a file"), tool("hidden", "Deferred tool")],
			options: { deferred: new Set(["hidden"]) },
		},
		{
			name: "budget-zero",
			tools: [tool("read", "Read a file")],
			options: { inlineBudget: 0 },
		},
		{
			name: "budget-tight",
			tools: [
				tool("mcp__docs__search", "Search the docs"),
				tool("mcp__docs__fetch", "Fetch a page"),
				tool("read", "Read a file"),
			],
			options: { namespaces: new Map([["mcp__docs__search", mcpNamespace], ["mcp__docs__fetch", mcpNamespace]]), inlineBudget: 40 },
		},
		{
			name: "output-fields",
			tools: [
				tool("bash", "Run a command", {
					type: "object",
					properties: { command: { type: "string" } },
					required: ["command"],
				}, {
					outputSchema: {
						type: "object",
						properties: {
							output: { type: "string" },
							exit_code: { type: "number" },
							full_output_path: { type: "string" },
						},
						required: ["output", "exit_code"],
					},
				}),
			],
			options: {},
		},
	];
	for (const { name, tools: caseTools, options } of descriptionInputs) {
		descriptionCases.push({
			name,
			input: {
				tools: caseTools.map((entry) => ({
					name: entry.name,
					description: entry.description,
					parameters: ordered(entry.parameters),
					outputSchema: entry.outputSchema ? ordered(entry.outputSchema) : null,
				})),
				namespaces: options.namespaces ? [...options.namespaces.entries()] : [],
				guidelines: options.guidelines ? [...options.guidelines.entries()] : [],
				deferred: options.deferred ? [...options.deferred] : [],
				models: options.models === true,
				inlineBudget: options.inlineBudget ?? null,
			},
			description: toolModule
				.createCodemodeDescription(caseTools, options)
				.split(configModule.getDocsPath())
				.join("<docs>"),
		});
	}

	// 2. One declaration, and the reach rules.
	const declaredTool = tool(
		"read",
		"  Read a file.  ",
		{ type: "object", properties: { path: { type: "string" } }, required: ["path"] },
	);
	const declaration = toolModule.toCodemodeDeclaration(declaredTool, ["Use it."]);
	const definition = toolModule.createCodemodeToolDefinition({});
	const reachCases = [];
	for (const code of [
		"const value = await tools.read({ path: 'a' })",
		"await searchTools('docs')",
		"await tools['mcp__docs__' + name]({})",
		"ALL_TOOLS_INDEX",
		"tools.mcp__docs__search({})",
	]) {
		reachCases.push({ code, reach: definition.reachesTools({ code }) });
	}

	// 3. Executions through the real sandbox.
	const readTool = tool(
		"read",
		"Read a file",
		{ type: "object", properties: { path: { type: "string" } }, required: ["path"] },
	);
	const failingTool = {
		name: "fail",
		description: "Always fails",
		parameters: { type: "object", properties: {} },
		execute: async () => ({ content: [{ type: "text", text: "boom" }], isError: true }),
	};
	const context = {
		tools: [readTool, failingTool],
		executeTool: async (name, args) => ({
			toolCall: { id: `call/${name}` },
			result: {
				content: [{ type: "text", text: `${name} of ${JSON.stringify(args)}` }],
			},
			isError: name === "fail",
		}),
		sessionManager: { getBranch: () => [] },
	};
	const executionCases = [];
	for (const [name, code] of [
		["calls-a-tool", 'const value = await tools.read({ path: "a.ts" }); text("got " + value); return value;'],
		["no-output", "const value = await tools.read({ path: 'b.ts' });"],
		["console", "console.log('one'); console.log('two'); return 42;"],
		["failing-call", 'try { await tools.fail({}); } catch (error) { text("caught: " + error.message); }'],
		["script-error", 'text("partial"); throw new Error("nope");'],
		["options-line", '// @options: {"max_output_tokens": 1000}\nreturn 1;'],
	]) {
		const result = await executeModule.executeCodemode("call", { code }, undefined, undefined, context, {});
		executionCases.push({ name, code, expected: normalized(result) });
	}

	// 4. The result renderer at two widths.
	const { colors, theme } = await fixedTheme(themeModule);
	const renderResult = rendererModule.codemodeRenderers.renderResult;
	const renderCases = [];
	const renderInputs = [
		{
			name: "calls-and-output",
			result: {
				content: [
					{ type: "text", text: "Script completed\nWall time 0.4 seconds\nOutput:\n" },
					{ type: "text", text: "the answer" },
				],
				details: {
					calls: [
						{ id: "c/1", name: "read", args: '{"path":"a.ts"}', status: "ok", durationMs: 120 },
						{ id: "c/2", name: "grep", args: '{"pattern":"x"}', status: "error", durationMs: 1500, error: "bad" },
					],
				},
			},
			options: { expanded: false, isPartial: false },
			context: { expanded: false, isPartial: false, showImages: false, isError: false, state: {} },
		},
		{
			name: "error-expanded",
			result: {
				content: [
					{ type: "text", text: "Script failed\nWall time 1.0 seconds\nOutput:\n" },
					{ type: "text", text: "Script error:\nError: nope\n\nNo tool calls were made." },
				],
				isError: true,
				details: { calls: [] },
			},
			options: { expanded: true, isPartial: false },
			context: { expanded: true, isPartial: false, showImages: false, isError: true, state: {} },
		},
		{
			name: "partial",
			result: {
				content: [],
				details: {
					calls: [{ id: "c/1", name: "read", args: "{}", status: "running" }],
				},
			},
			options: { expanded: false, isPartial: true },
			context: { expanded: false, isPartial: true, showImages: false, isError: false, state: {} },
		},
		{
			name: "priced-calls",
			result: {
				content: [],
				details: {
					calls: [
						{ id: "c/1", name: "models.classify", args: "typesafe/jev", status: "ok", cost: 0.0042 },
						{ id: "c/2", name: "models.classify", args: "typesafe/jev", status: "ok", cost: 0.0158 },
					],
					fullOutputPath: "/tmp/pi-codemode/out.txt",
				},
			},
			options: { expanded: false, isPartial: false },
			context: { expanded: false, isPartial: false, showImages: false, isError: false, state: {} },
		},
	];
	for (const { name, result, options, context } of renderInputs) {
		const lines = [];
		for (const width of [60, 100]) {
			const component = renderResult(result, options, theme, context);
			lines.push({ width, lines: component.render(width) });
		}
		renderCases.push({
			name,
			result,
			options,
			isError: context.isError === true,
			expected: lines,
		});
	}

	return {
		source: [`${SRC}/extensions/codemode/tool.ts`, `${SRC}/extensions/codemode/execute.ts`, `${SRC}/extensions/codemode/renderer.ts`],
		docsPath: "<docs>",
		themeColors: colors,
		descriptions: descriptionCases,
		declaration: {
			input: {
				name: declaredTool.name,
				description: declaredTool.description,
				parameters: ordered(declaredTool.parameters),
			},
			guidelines: ["Use it."],
			expected: {
				...declaration,
				inputSchema: ordered(declaration.inputSchema),
				outputSchema: ordered(declaration.outputSchema),
			},
		},
		toolDefinition: {
			name: definition.name,
			label: definition.label,
			promptSnippet: definition.promptSnippet,
			promptGuidelines: definition.promptGuidelines,
			parameters: definition.parameters,
			exposure: definition.exposure,
			schemaDescription: toolModule.codemodeSchema.properties.code.description,
			inlineBudget: toolModule.DEFAULT_CODEMODE_INLINE_BUDGET,
			storeEntryType: toolModule.CODEMODE_STORE_ENTRY_TYPE,
			toolName: toolModule.CODEMODE_TOOL_NAME,
		},
		reach: reachCases,
		executions: executionCases,
		renderer: renderCases,
	};
}

if (import.meta.url === `file://${process.argv[1]}`) {
	process.stdout.write(`${JSON.stringify(await generate(), null, "\t")}\n`);
}
