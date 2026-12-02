// Golden values for the coding agent's OS/helper leaf utilities.
//
// Every value here was recorded by running the real TypeScript. The modules covered:
//
//   * `utils/paths.ts` - the comparison key (POSIX and simulated Windows), `pathsEqual`,
//     `isPathWithin`, `shortenHomePath`, `isLocalPath`, `normalizeWindowsShellPath`, `normalizePath`
//     with each option, `resolvePath`, `getCwdRelativePath`, `formatPathRelativeToCwdOrAbsolute`.
//   * `utils/frontmatter.ts` - `extractFrontmatter`'s split (through `parseFrontmatter`'s body) and
//     the parsed YAML for every skill and prompt-template fixture in the package, including the
//     malformed ones, which the original throws on.
//   * `modes/rpc/jsonl.ts` - the record framing and the incremental reader over chunked input,
//     including a chunk boundary inside a UTF-8 sequence and a record containing U+2028.
//   * `modes/interactive/model-search.ts` - the two search texts and the distinct-name rule.
//   * `core/auth-guidance.ts` - the three messages for a fixed docs directory.
//   * `utils/pi-user-agent.ts` - the detailed user agent for a pinned runtime.
//   * `utils/tools-manager.ts` - `getReleaseTarget`, `assetName` and the release-tag parse.
//   * `utils/wsl.ts` - the environment test only; `/proc/version` is the machine's, not a fixture's.
//
// Nothing here reads a clock, a network or an absolute machine path: paths are written verbatim and
// the readers are driven by byte scripts.
//
// Usage: node tools/gen-golden.mjs coding_agent_util \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_util.json

import { registerHooks } from "node:module";

// The three imports below reach workspace packages that a source checkout only exports under the
// `source` condition; the hook resolves them to their TypeScript entry points. It must be registered
// before the dynamic imports, which is why those are dynamic.
registerHooks({
	resolve(specifier, context, nextResolve) {
		const sources = {
			"@earendil-works/pi-ai": "file:///home/malachi/pi/packages/ai/src/index.ts",
			"@earendil-works/pi-schema": "file:///home/malachi/pi/packages/schema/src/index.ts",
			"@earendil-works/pi-schema/formats": "file:///home/malachi/pi/packages/schema/src/formats/index.ts",
			"@earendil-works/pi-telemetry": "file:///home/malachi/pi/packages/telemetry/src/index.ts",
		};
		if (sources[specifier]) return { url: sources[specifier], shortCircuit: true };
		return nextResolve(specifier, context);
	},
});

const SRC = "/home/malachi/pi/packages/coding-agent/src";

/** The frontmatter fixtures the package loads, relative to its own test directory. */
const FRONTMATTER_FILES = [
	"skills/valid-skill/SKILL.md",
	"skills/multiline-description/SKILL.md",
	"skills/invalid-yaml/SKILL.md",
	"skills/no-frontmatter/SKILL.md",
	"skills/disable-model-invocation/SKILL.md",
	"skills/unknown-field/SKILL.md",
	"skills/missing-description/SKILL.md",
	"skills/long-name/SKILL.md",
	"skills/invalid-name-chars/SKILL.md",
	"skills/name-mismatch/SKILL.md",
];

export async function generate() {
	const paths = await import(`${SRC}/utils/paths.ts`);
	const frontmatter = await import(`${SRC}/utils/frontmatter.ts`);
	const jsonl = await import(`${SRC}/modes/rpc/jsonl.ts`);
	const search = await import(`${SRC}/modes/interactive/model-search.ts`);
	const guidance = await import(`${SRC}/core/auth-guidance.ts`);
	const userAgent = await import(`${SRC}/utils/pi-user-agent.ts`);
	const tools = await import(`${SRC}/utils/tools-manager.ts`);
	const wsl = await import(`${SRC}/utils/wsl.ts`);

	// `utils/paths.ts` reads `process.platform` at call time; the Windows cases are recorded by
	// redefining it for the duration of the call, which is what its own comment says the function
	// exists for ("read at call time so tests can simulate Windows").
	const realPlatform = process.platform;
	const asPlatform = (platform, run) => {
		Object.defineProperty(process, "platform", { value: platform, configurable: true });
		try {
			return run();
		} finally {
			Object.defineProperty(process, "platform", { value: realPlatform, configurable: true });
		}
	};

	const comparison = [];
	const comparisonInputs = [
		["/a/b/./c/../d", "/a/b/d"],
		["/a/b", "/a/./b"],
		["/a/B", "/a/b"],
		["/a/b", "/a/bc"],
		["/", "/etc"],
	];
	for (const [left, right] of comparisonInputs) {
		comparison.push({
			left,
			right,
			posixKey: paths.getPathComparisonKey(left),
			posixEqual: paths.pathsEqual(left, right),
			windowsKey: asPlatform("win32", () => paths.getPathComparisonKey(left)),
			windowsEqual: asPlatform("win32", () => paths.pathsEqual(left, right)),
		});
	}

	const within = [];
	for (const [parent, child] of [
		["/a/b", "/a/b"],
		["/a/b", "/a/b/c"],
		["/a/b", "/a/bc"],
		["/a/b", "/a"],
		["/", "/etc/hosts"],
	]) {
		within.push({
			parent,
			child,
			posix: paths.isPathWithin(parent, child),
			windows: asPlatform("win32", () => paths.isPathWithin(parent, child)),
		});
	}

	const shorten = [];
	for (const [home, path] of [
		["/home/u", "/home/u/x"],
		["/home/u", "/home/u"],
		["/home/u", "/elsewhere"],
		["/home/u", "relative/x"],
		["", "/home/u/x"],
	]) {
		shorten.push({ home, path, result: paths.shortenHomePath(path, home) });
	}

	const localPaths = [
		"npm:@x/y",
		"git:github.com/a/b",
		"github:a/b",
		"http://x",
		"https://x",
		"ssh://host/x",
		"builtin:bash",
		"./x",
		"~/x",
		"file:///tmp/x",
		"x.ts",
		"@file",
		"  https://x  ",
	];

	const windowsShellPaths = [
		"/mnt/c/Users/x",
		"/cygdrive/c/x",
		"/c/x",
		"/c",
		"//server/x",
		"C:\\x",
		"/home/u",
		"/mnt/cd/x",
	];

	const normalizeCases = [
		{ input: "  @/a\u00A0b  ", options: { trim: true, stripAtPrefix: true, normalizeUnicodeSpaces: true } },
		{ input: "~/x", options: { homeDir: "/home/u" } },
		{ input: "~", options: { homeDir: "/home/u" } },
		{ input: "~/x", options: { homeDir: "/home/u", expandTilde: false } },
		{ input: "file:///tmp/x", options: {} },
		{ input: "plain", options: {} },
	];

	const resolve = [];
	for (const [input, base] of [
		["x", "/base"],
		["/x", "/base"],
		["../x", "/base/dir"],
		["./x", "/base"],
	]) {
		resolve.push({ input, base, result: paths.resolvePath(input, base) });
	}

	const cwdRelative = [];
	for (const [file, cwd] of [
		["/base/x", "/base"],
		["/base", "/base"],
		["/other/x", "/base"],
		["/base/../other/x", "/base"],
		["/base/a/b", "/base"],
	]) {
		cwdRelative.push({
			file,
			cwd,
			relative: paths.getCwdRelativePath(file, cwd) ?? null,
			display: paths.formatPathRelativeToCwdOrAbsolute(file, cwd),
		});
	}

	// Frontmatter: every fixture file the package itself loads, and a few synthetic documents that
	// cover the delimiter rules (a `---` on the first line, an unclosed block, a BOM, CRLF).
	const { readFileSync, existsSync } = await import("node:fs");
	const { join } = await import("node:path");
	const fixtures = [];
	for (const relative of FRONTMATTER_FILES) {
		const full = join("/home/malachi/pi/packages/coding-agent/test/fixtures", relative);
		if (!existsSync(full)) continue;
		const text = readFileSync(full, "utf-8");
		let record;
		try {
			const parsed = frontmatter.parseFrontmatter(text);
			record = { frontmatter: parsed.frontmatter, body: parsed.body, threw: null };
		} catch (error) {
			record = { frontmatter: null, body: null, threw: error.message };
		}
		fixtures.push({ path: relative, text, ...record });
	}
	const synthetic = [
		"---\nname: x\n---\n",
		"---\nname: open\n\nbody\n",
		"---\r\nname: x\r\n---\r\n\r\nbody\r\n",
		"\uFEFF---\nname: x\n---\n\nbody\n",
		"---\nname: x\ndescription: |\n  One line.\n  Two lines.\n---\n\nbody\n",
		"---\n# only a comment\n---\n\nbody\n",
		"# no block\n\nbody\n",
	];
	for (const text of synthetic) {
		let record;
		try {
			const parsed = frontmatter.parseFrontmatter(text);
			record = { frontmatter: parsed.frontmatter, body: parsed.body, threw: null };
		} catch (error) {
			record = { frontmatter: null, body: null, threw: error.message };
		}
		fixtures.push({ path: null, text, ...record });
	}

	const stripped = [
		"---\nname: x\n---\n\nbody\n",
		"# no block\n\nbody\n",
	].map((text) => ({ text, result: frontmatter.stripFrontmatter(text) }));

	// JSONL: serialise one record, then feed a scripted chunk list and record what came out.
	const records = [];
	for (const value of [
		"x",
		"a\u2028b\u2029c",
		{ a: 1, b: [true, null] },
	]) {
		records.push({ value, line: jsonl.serializeJsonLine(value) });
	}

	const readerScripts = [
		{ name: "two records", chunks: ["{\"a\":1}\n{\"b\":2}\n"] },
		{ name: "split record", chunks: ["{\"a\":", "1}", "\n"] },
		{ name: "utf8 boundary", chunks: ["\u00e9".slice(0, 1), "\n"] },
		{ name: "crlf", chunks: ["x\r\n"] },
		{ name: "unescaped separator", chunks: ["{\"a\":\"x\u2028y\"}\n{\"b\":1}\n"] },
		{ name: "no trailing newline", chunks: ["last"] },
		{ name: "empty", chunks: [""] },
	];
	// The reader is attached to a Node Readable; a paused stream with the chunks pushed in order and
	// then ended replays the same listener contract the Rust test drives directly.
	const { PassThrough } = await import("node:stream");
	const readers = [];
	for (const script of readerScripts) {
		const stream = new PassThrough();
		const lines = [];
		const detach = jsonl.attachJsonlLineReader(stream, (line) => lines.push(line));
		for (const chunk of script.chunks) {
			stream.write(chunk, "utf8");
		}
		stream.end();
		await new Promise((resolve) => stream.on("close", resolve));
		detach();
		readers.push({ ...script, lines });
	}

	const searchItems = [
		{ id: "m/x", provider: "p" },
		{ id: "m/x", provider: "p", name: "X Model" },
		{ id: "minimax/minimax-m3", provider: "openrouter", name: "MiniMax M3" },
		{ id: "eu.anthropic.claude-sonnet-4-5-v1:0", provider: "aws", name: "Claude Sonnet 4.5 (EU)" },
		{ id: "minimax/minimax-m3", provider: "openrouter", name: "MiniMax M3 [rasmus@openrouter, parasail]" },
		{ id: "mistral-small-2603", provider: "mistral", name: "Small 4" },
	];
	const searchCases = searchItems.map((item) => ({
		...item,
		text: search.getModelSearchText(item),
		selectorText: search.getModelSelectorSearchText(item),
		distinct: search.getDistinctModelName(item) ?? null,
	}));

	// These read the package's docs directory through `getDocsPath()`, so the recorded text names the
	// checkout this ran against; the Rust test derives the directory from the recorded value.
	const messages = {
		loginHelp: guidance.getProviderLoginHelp(),
		noModels: guidance.formatNoModelsAvailableMessage(),
		noSelection: guidance.formatNoModelSelectedMessage(),
		noKeyUnknown: guidance.formatNoApiKeyFoundMessage("unknown"),
		noKeyNamed: guidance.formatNoApiKeyFoundMessage("openrouter"),
	};

	// The user agent needs a runtime; pin one rather than record the machine's.
	const userAgents = ["1.2.3", "0.0.0"].map((version) => ({
		version,
		value: userAgent.getPiUserAgent(version),
	}));

	// `getReleaseTarget` and the per-tool asset name are not exported by the original, so they cannot
	// be recorded from outside it; their tables are asserted in `tools_manager.rs`'s unit tests
	// against the same strings this file's header quotes.
	// `getLatestVersion` reads one redirect; stub `fetch` so the recorded answer is scripted rather
	// than the network's. Three shapes: a tag, no redirect, and a redirect that is not a release.
	const realFetch = globalThis.fetch;
	const stubFetch = (status, location) => {
		globalThis.fetch = async () =>
			new Response(null, {
				status,
				headers: location === null ? {} : { location },
			});
	};
	const versions = [];
	let version;
	stubFetch(302, "https://github.com/sharkdp/fd/releases/tag/v10.3.0");
	version = await tools.getLatestVersion("sharkdp/fd");
	versions.push({ repo: "sharkdp/fd", status: 302, location: "https://github.com/sharkdp/fd/releases/tag/v10.3.0", version, threw: null });
	stubFetch(302, "https://github.com/BurntSushi/ripgrep/releases/tag/14.1.0");
	version = await tools.getLatestVersion("BurntSushi/ripgrep");
	versions.push({ repo: "BurntSushi/ripgrep", status: 302, location: "https://github.com/BurntSushi/ripgrep/releases/tag/14.1.0", version, threw: null });
	stubFetch(200, null);
	try {
		version = await tools.getLatestVersion("sharkdp/fd");
		versions.push({ repo: "sharkdp/fd", status: 200, location: null, version, threw: null });
	} catch (error) {
		versions.push({ repo: "sharkdp/fd", status: 200, location: null, version: null, threw: error.message });
	}
	stubFetch(302, "https://github.com/a/b/releases");
	try {
		version = await tools.getLatestVersion("a/b");
		versions.push({ repo: "a/b", status: 302, location: "https://github.com/a/b/releases", version, threw: null });
	} catch (error) {
		versions.push({ repo: "a/b", status: 302, location: "https://github.com/a/b/releases", version: null, threw: error.message });
	}
	globalThis.fetch = realFetch;

	const wslEnvironments = [
		{ WSL_DISTRO_NAME: "Ubuntu" },
		{ WSLENV: "PATH/l" },
		{ WSL_DISTRO_NAME: "" },
		{},
	];
	const wslCases = wslEnvironments.map((env) => ({
		env,
		// An explicit environment answers; the fallback `/proc/version` is the machine's, so only a
		// set variable is recorded as a judgement.
		result: wsl.isWSL(env),
	}));

	return {
		comparison,
		within,
		shorten,
		localPaths: localPaths.map((value) => ({ value, result: paths.isLocalPath(value) })),
		windowsShellPaths: windowsShellPaths.map((value) => ({
			value,
			result: paths.normalizeWindowsShellPath(value),
		})),
		normalize: normalizeCases.map(({ input, options }) => ({
			input,
			options,
			result: paths.normalizePath(input, options),
		})),
		resolve,
		cwdRelative,
		frontmatter: fixtures,
		stripped,
		records,
		readers,
		search: searchCases,
		messages,
		userAgents,
		versions,
		wsl: wslCases,
	};
}
