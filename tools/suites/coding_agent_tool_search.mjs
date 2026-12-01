// Golden values for the search, listing and shell tools.
//
// The suite imports the real `core/tools/{grep,find,ls,powershell}.ts` and records what they return. The
// three search tools shell out (ripgrep, fd) and depend on the TUI only through their renderers, so what
// this records is exactly the part the port has to match:
//
//   1. `grep` - the tool run against real files in a temp directory, covering a plain search, context
//      lines, the match limit with its trailing context, a long line, a glob filter, an unanchored glob
//      and the two failure paths. The recorded answer is the model-visible text plus `details`, which is
//      where the line protocol's arithmetic shows.
//   2. `relativize` - `relativizeFindResultPath`, which is exported and decides every find result's
//      shape.
//   3. `glob` - minimatch, which the original uses on Windows only, over the patterns the tool's
//      `pattern` argument documents. Recorded from the real package in `node_modules` with the options
//      the tool passes (`dot`, `noext`, `nocase`), so the port's matcher is compared against minimatch
//      rather than against a reading of it.
//   4. `ls` - the tool run against a real directory with mixed case and a subdirectory, so the sort
//      order and the `/` suffix are the original's.
//   5. `powershell` - the definition's metadata and its system prompt contribution. The two command
//      constants are module-private in the original, so they are asserted in the module's own test
//      against the literals the source writes; the definition shape is what this records.
//
// `find`'s fd invocation cannot be recorded: `fd` is not installed on this machine, so
// `createFindToolDefinition().execute()` fails before it lists anything. The argument construction is
// therefore compared against a direct reading of `find.ts` in the module's unit tests, and that gap is
// stated in the port's report rather than papered over.

import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Minimatch } from "/home/malachi/pi/node_modules/minimatch/dist/esm/index.js";

const SRC = "/home/malachi/pi/packages/coding-agent/src";

/** The temp directory every case ran in, replaced so a recorded answer does not embed it. */
let ROOT = "";

function record(value) {
	return JSON.stringify(value).split(ROOT).join("<cwd>");
}

function caseOf(name, input, expected) {
	return { name, input, expected: record(expected) };
}

/** The parts of a `ToolResult` this suite compares. */
function resultShape(result) {
	return {
		text: result.content
			.map((block) => (block.type === "text" ? block.text : `[${block.type}]`))
			.join(""),
		details: result.details ?? null,
	};
}

/**
 * A grep result's text with its lines sorted.
 *
 * ripgrep's walker is parallel, so the order of matches *across files* is not stable between runs on the
 * same tree - measuring it several times gives different orders. The order within a file is the line
 * order, and every limit case here is single-file, so sorting the output lines makes the recorded answer
 * a property of the search rather than of one run's scheduling. The test sorts the port's lines the same
 * way and says so.
 */
function sortedText(shape) {
	// The notice block is a suffix, not a line, so it is split off before sorting and put back.
	const marker = shape.text.lastIndexOf("\n\n[");
	if (marker === -1) return { ...shape, text: shape.text.split("\n").sort().join("\n") };
	const body = shape.text.slice(0, marker);
	const notice = shape.text.slice(marker);
	return { ...shape, text: `${body.split("\n").sort().join("\n")}${notice}` };
}

async function attempt(run) {
	try {
		return { ok: true, value: await run() };
	} catch (error) {
		return { ok: false, error: error instanceof Error ? error.message : String(error) };
	}
}

export async function generate() {
	const grep = await import(`${SRC}/core/tools/grep.ts`);
	const find = await import(`${SRC}/core/tools/find.ts`);
	const ls = await import(`${SRC}/core/tools/ls.ts`);
	const powershell = await import(`${SRC}/core/tools/powershell.ts`);

	const root = mkdtempSync(join(tmpdir(), "pi-search-tools-"));
	ROOT = root;

	// A tree with a directory, a file at the root, a long line, and enough matches to hit a limit.
	mkdirSync(join(root, "src"));
	writeFileSync(join(root, "src", "a.ts"), "alpha\nfoo bar\nfoo baz\nfoo qux\n");
	writeFileSync(join(root, "b.ts"), "foo at the root\n");
	writeFileSync(join(root, "src", "long.txt"), `${"z".repeat(600)}\n`);
	writeFileSync(
		join(root, "many.txt"),
		Array.from({ length: 12 }, (_, index) => `needle ${index}`).join("\n") + "\n",
	);
	writeFileSync(join(root, "context.txt"), "one\ntwo\nneedle\nthree\nfour\n");
	writeFileSync(join(root, "Case.txt"), "FOO upper\n");

	try {
		const definition = grep.createGrepToolDefinition(root);
		const run = (params) =>
			definition.execute("call", params, undefined, undefined, undefined);

		const grepCases = [];
		const grepInputs = [
			["plain", { pattern: "foo" }],
			["context", { pattern: "needle", path: "context.txt", context: 1 }],
			["limit", { pattern: "needle", path: "many.txt", limit: 3 }],
			["limit-with-context", { pattern: "needle", path: "many.txt", limit: 2, context: 1 }],
			["long-line", { pattern: "zzz", path: "src/long.txt" }],
			["glob", { pattern: "foo", glob: "src/*.ts" }],
			["glob-unanchored", { pattern: "foo", glob: "*.ts" }],
			["literal", { pattern: "foo b", literal: true }],
			["ignore-case", { pattern: "FOO", ignoreCase: true, path: "Case.txt" }],
			["no-match", { pattern: "nothinghere" }],
			["missing-path", { pattern: "foo", path: "nowhere" }],
			["single-file", { pattern: "foo", path: "b.ts" }],
		];
		for (const [name, params] of grepInputs) {
			grepCases.push(
				caseOf(
					name,
					{ params },
					await attempt(async () => sortedText(resultShape(await run(params)))),
				),
			);
		}

		// 2. `relativizeFindResultPath`, exported so it can be called directly.
		const relativizeCases = [];
		const relativizeInputs = [
			["inside", "/work/src/a.ts", "/work"],
			["trailing-slash", "/work/src/dir/", "/work"],
			["outside", "/other/a.ts", "/work"],
			["already-relative", "src/a.ts", "/work"],
			["root-itself", "/work", "/work"],
		];
		for (const [name, resultPath, searchPath] of relativizeInputs) {
			relativizeCases.push(
				caseOf(name, { resultPath, searchPath }, find.relativizeFindResultPath(resultPath, searchPath)),
			);
		}

		// 3. minimatch, with the options the tool passes on Windows.
		const globCases = [];
		const patterns = ["*.ts", "src/**/*.ts", "src/**", "a?c", "file[0-9].txt", "file[!0-9].txt", "*.{ts,tsx}", "{src,test}/{a,b}.ts", "/work/src/*.ts"];
		const paths = ["a.ts", "src/a.ts", "src/deep/a.ts", "src", "abc", "file7.txt", "filex.txt", "a.tsx", "test/b.ts", "/work/src/a.ts"];
		for (const pattern of patterns) {
			for (const path of paths) {
				const matcher = new Minimatch(pattern.replace(/\/\*\*$/, "/**/*"), { dot: true, noext: true, nocase: false });
				globCases.push(caseOf(`${pattern} :: ${path}`, { pattern, path }, matcher.match(path)));
			}
		}
		for (const [name, pattern, path] of [
			["case-sensitive", "Src/*.TS", "Src/a.TS"],
			["case-sensitive-miss", "Src/*.TS", "src/a.ts"],
			["nocase", "src/*.ts", "SRC/A.TS"],
		]) {
			const nocase = name === "nocase";
			const matcher = new Minimatch(pattern, { dot: true, noext: true, nocase });
			globCases.push(caseOf(name, { pattern, path }, matcher.match(path)));
		}

		// 4. `ls` over a real directory: mixed case, a nested directory, a dotfile.
		mkdirSync(join(root, "listing"));
		writeFileSync(join(root, "listing", "b.txt"), "");
		writeFileSync(join(root, "listing", "A.txt"), "");
		writeFileSync(join(root, "listing", "c.txt"), "");
		writeFileSync(join(root, "listing", "B.txt"), "");
		writeFileSync(join(root, "listing", ".hidden"), "");
		mkdirSync(join(root, "listing", "sub"));
		const lsDefinition = ls.createLsToolDefinition(root);
		const lsCases = [];
		for (const [name, params] of [
			["sorted", { path: "listing" }],
			["limited", { path: "listing", limit: 2 }],
			["missing", { path: "nowhere" }],
			["a-file", { path: "b.ts" }],
		]) {
			lsCases.push(
				caseOf(
					name,
					{ params },
					await attempt(async () =>
						resultShape(await lsDefinition.execute("call", params, undefined, undefined, undefined)),
					),
				),
			);
		}

		// 5. The PowerShell definition's metadata, which does not need Windows.
		const powershellDefinition = powershell.createPowerShellToolDefinition(root);
		const powershellCases = [
			caseOf("definition", {}, {
				name: powershellDefinition.name,
				label: powershellDefinition.label,
				description: powershellDefinition.description,
				promptSnippet: powershellDefinition.promptSnippet ?? null,
				promptGuidelines: powershellDefinition.promptGuidelines ?? null,
				parameters: powershellDefinition.parameters,
				contribution: powershell.powershellToolSystemPromptContribution,
			}),
		];

		// 6. The `tool_search` tool: the ranker, the document it ranks, and what a search loads.
		const toolSearch = await import(`${SRC}/extensions/tool-search/tool.ts`);

		const tokenizeCases = [];
		for (const text of [
			"Reads the Thread_Reads of an app",
			"HTTPServer",
			"readFileSync",
			"MCP tool: search the issues",
			"keresés a fájlban",
		]) {
			tokenizeCases.push({ text, tokens: toolSearch.tokenize(text) });
		}

		const namespaced = {
			name: "mcp__docs",
			description: "Documentation tools",
			instructions: "Search before fetching.",
		};
		const documents = [
			{
				name: "read",
				description: "Read a file from disk",
				parameters: {
					type: "object",
					properties: { path: { type: "string", description: "File to read" } },
					required: ["path"],
				},
			},
			{
				name: "mcp__docs__search",
				description: "Search the documentation",
				parameters: {
					type: "object",
					properties: { query: { type: "string" }, limit: { type: "number" } },
					required: ["query"],
				},
			},
			{
				name: "mcp__issues__create",
				description: "Open an issue in the tracker",
				parameters: {
					type: "object",
					properties: {
						title: { type: "string", description: "Issue title" },
						body: { $ref: "#/$defs/body" },
					},
					$defs: { body: { type: "object", properties: { text: { type: "string" } } } },
				},
			},
			{
				name: "screenshot",
				description: "Capture a window as an image",
				parameters: { type: "object", properties: { window: { type: "string" } } },
			},
			{
				name: "window",
				description: "List the open windows",
				parameters: { type: "object", properties: {} },
			},
		];
		/**
		 * An object as ordered entries. A fixture is parsed by `serde_json`, whose object map is
		 * sorted in this workspace, so a plain JSON object would lose the property order that
		 * `createToolSearchDocument`'s text depends on.
		 */
		const ordered = (value) => {
			if (Array.isArray(value)) return value.map(ordered);
			if (value && typeof value === "object") {
				return { __entries: Object.entries(value).map(([key, entry]) => [key, ordered(entry)]) };
			}
			return value;
		};

		const documentCases = documents.map((tool) => ({
			tool: { ...tool, parameters: ordered(tool.parameters) },
			namespace: tool.name.startsWith("mcp__") ? namespaced : undefined,
			document: toolSearch.createToolSearchDocument(
				tool,
				tool.name.startsWith("mcp__") ? namespaced : undefined,
			),
		}));

		const ranker = new toolSearch.Bm25Ranker();
		const rankingCases = [];
		for (const [query, limit] of [
			["read", 8],
			["search the documentation", 2],
			["issue title", 8],
			["screenshot window", 8],
			["thread_read", 8],
			["the of and", 8],
			["izzy", 0],
			["mcp docs", 1],
		]) {
			const ranked = ranker.rank(
				query,
				documentCases.map((entry) => entry.document),
				limit,
			);
			rankingCases.push({
				query,
				limit,
				matches: ranked.map((match) => ({ name: match.name, score: Number(match.score.toFixed(9)) })),
			});
		}

		// A session whose tools are three searchable ones and one already active.
		const toolInfos = [
			{ ...documents[0], exposure: "direct" },
			{ ...documents[1], exposure: "deferred", namespace: namespaced },
			{ ...documents[2], exposure: "codemode", namespace: namespaced },
			{ ...documents[3], exposure: "deferred" },
		];
		let activated = ["read"];
		const fakeApi = {
			getAllTools: () => toolInfos,
			getActiveTools: () => activated,
			setActiveTools: (names) => {
				activated = names;
			},
		};
		const searchDefinition = toolSearch.createToolSearchToolDefinition({ tools: fakeApi });
		const searchCases = [];
		for (const params of [{ query: "documentation" }, { query: "issue" , limit: 1 }, { query: "  " }, { query: "x", limit: 0 }]) {
			activated = ["read"];
			const outcome = await attempt(async () => {
				const result = await searchDefinition.execute("call", params, undefined, undefined, undefined);
				return {
					text: result.content.map((block) => block.text).join(""),
					details: result.details,
					activated,
				};
			});
			searchCases.push(caseOf(String(params.query), { params }, outcome));
		}

		return {
			grepTool: grepCases,
			relativize: relativizeCases,
			glob: globCases,
			lsTool: lsCases,
			powershell: powershellCases,
			toolSearch: {
				tokenize: tokenizeCases,
				documents: documentCases,
				ranking: rankingCases,
				definition: {
					name: searchDefinition.name,
					label: searchDefinition.label,
					description: searchDefinition.description,
					promptSnippet: searchDefinition.promptSnippet,
					parameters: searchDefinition.parameters,
					exposure: searchDefinition.exposure,
					reachesTools: searchDefinition.reachesTools({}),
					defaultActive: searchDefinition.defaultActive ?? null,
					constantDescription: toolSearch.TOOL_SEARCH_DESCRIPTION,
					defaultLimit: toolSearch.DEFAULT_TOOL_SEARCH_LIMIT,
				},
				search: searchCases,
			},
		};
	} finally {
		rmSync(root, { recursive: true, force: true });
	}
}
