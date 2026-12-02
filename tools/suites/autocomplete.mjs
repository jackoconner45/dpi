// Golden values for the autocomplete layer: token extraction, path prefixes, listings, fd walks,
// applied completions and provider composition.
//
// Everything here comes from calling the original TypeScript. Two pieces of environment are
// replaced so the values do not depend on the machine:
//
//   * `$HOME` points at the fixture tree, so `~` expands to a checked-in directory.
//   * `fd` is a fake `spawn`: it records the argv the provider would run and answers with canned
//     paths. The fd on this machine is not installed, and even with it installed the walk would
//     depend on the working tree.
//
// The fixture tree's absolute path is written as `<tree>` in the output; the Rust side substitutes
// its own path.

import cp from "node:child_process";
import module from "node:module";
import path from "node:path";
import { EventEmitter } from "node:events";
import { PassThrough } from "node:stream";
import { fileURLToPath } from "node:url";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const TREE = path.resolve(HERE, "../../crates/dpi-tui/tests/fixtures/autocomplete-tree");

/** A deterministic generator, so the random corpus is identical on every run. */
function mulberry32(seed) {
	return () => {
		seed = (seed + 0x6d2b79f5) | 0;
		let t = seed;
		t = Math.imul(t ^ (t >>> 15), t | 1);
		t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
		return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
	};
}

/** Absolute paths in the output become `<tree>`, so both sides can compare them. */
function withTree(value) {
	return JSON.parse(JSON.stringify(value).split(JSON.stringify(TREE).slice(1, -1)).join("<tree>"));
}

/** The UTF-8 byte offset of a UTF-16 index, which is the unit the Rust side slices by. */
function byteOffset(text, index) {
	return Buffer.byteLength(text.slice(0, index), "utf8");
}

/** A byte cursor for a line and its UTF-16 cursor. */
function byteCol(lines, cursorLine, cursorCol) {
	return byteOffset(lines[cursorLine] ?? "", cursorCol);
}

/**
 * Replace `child_process.spawn` with a fake `fd` that records its argv and prints canned paths.
 *
 * The shallow walk is the one with `--max-depth`; it answers like fd's depth-limited listing, with
 * only top-level paths. Both walks include a `.git` path, which the provider must drop, and a
 * directory marked by a trailing separator. A walk scoped to a subdirectory answers with paths
 * relative to that subdirectory, which is what fd reports and what the provider re-attaches to the
 * typed directory.
 */
function installFakeFd(calls) {
	// What fd prints for a walk of the fixture tree, relative to `--base-directory`, as fd reports
	// it: directories end in a separator, and a walk scoped to a subdirectory reports paths relative
	// to that subdirectory.
	const LISTS = {
		"": [
			"a.txt",
			"README.md",
			"src/",
			"src/main.rs",
			"src/lib.rs",
			"src/util/",
			"src/util/helper.rs",
			"dir one/",
			"dir one/inside.txt",
			"deep/",
			"deep/nested/",
			"deep/nested/nested.rs",
			".git/",
			".git/config",
		],
		"src/": ["main.rs", "lib.rs", "util/", "util/helper.rs"],
		"dir one/": ["inside.txt"],
		"deep/": ["nested/", "nested/nested.rs"],
	};

	cp.spawn = (program, args) => {
		calls.push({ program, args });
		const child = new EventEmitter();
		const stdout = new PassThrough();
		child.stdout = stdout;
		child.exitCode = null;
		child.kill = () => {};

		const base = path.resolve(args[args.indexOf("--base-directory") + 1]);
		const relative = path.relative(TREE, base);
		const scoped = relative ? `${relative.replace(/\\/g, "/")}/` : "";
		const listing = LISTS[scoped] ?? [];
		// `--max-depth 1` keeps the entries that are directly inside the base directory.
		const lines = args.includes("--max-depth")
			? listing.filter((line) => !line.replace(/\/$/, "").includes("/"))
			: listing;

		stdout.end(lines.length ? `${lines.join("\n")}\n` : "");
		stdout.once("end", () => child.emit("close", 0));
		return child;
	};
	module.syncBuiltinESMExports();
}

export async function generate() {
	const previousHome = process.env.HOME;
	process.env.HOME = TREE;
	const fdCalls = [];
	installFakeFd(fdCalls);

	const { CombinedAutocompleteProvider } = await import(
		"/home/malachi/pi/packages/tui/src/autocomplete.ts"
	);
	const { autocompleteSeparatorRegex } = await import("/home/malachi/pi/packages/tui/src/utils.ts");

	const provider = new CombinedAutocompleteProvider([], TREE, "/fake/fd");
	const commandsProvider = new CombinedAutocompleteProvider(COMMANDS, TREE, "/fake/fd");
	const signal = new AbortController().signal;

	/** Every character the separator regex matches, which is the whole predicate. */
	const separators = [];
	for (let codePoint = 0; codePoint <= 0x10ffff; codePoint++) {
		if (codePoint >= 0xd800 && codePoint <= 0xdfff) continue;
		if (autocompleteSeparatorRegex.test(String.fromCodePoint(codePoint))) {
			separators.push(codePoint);
		}
	}

	/** Token extraction: the two entry points and both extraction modes. */
	const tokens = [];
	for (const text of TOKEN_TEXTS) {
		tokens.push({
			text,
			atPrefix: provider["extractAtPrefix"](text),
			pathPrefix: provider["extractPathPrefix"](text, false),
			forcedPrefix: provider["extractPathPrefix"](text, true),
		});
	}

	/**
	 * Random token texts over the characters that matter for extraction, so the matrix above is not
	 * the only evidence: delimiters, separators, wrappers, quotes, `@` and CJK punctuation.
	 */
	const random = mulberry32(0xacce55);
	const ALPHABET = ["s", "r", "c", "/", ".", "~", "@", '"', "'", "(", ")", "[", "]", "`", " ", "\t", "=", "日", "。", "、", "-", "a"];
	for (let i = 0; i < 400; i++) {
		let text = "";
		const length = Math.floor(random() * 10);
		for (let j = 0; j < length; j++) text += ALPHABET[Math.floor(random() * ALPHABET.length)];
		tokens.push({
			text,
			atPrefix: provider["extractAtPrefix"](text),
			pathPrefix: provider["extractPathPrefix"](text, false),
			forcedPrefix: provider["extractPathPrefix"](text, true),
		});
	}

	/** `node:path` semantics for the helpers the provider builds every displayed path with. */
	const paths = [];
	for (const args of JOIN_ARGS) {
		paths.push({ op: "join", args, result: path.join(...args) });
	}
	for (const value of DIRNAME_ARGS) {
		paths.push({ op: "dirname", args: [value], result: path.dirname(value) });
	}
	for (const value of BASENAME_ARGS) {
		paths.push({ op: "basename", args: [value], result: path.basename(value) });
	}
	for (const value of NORMALIZE_ARGS) {
		paths.push({ op: "normalize", args: [value], result: path.normalize(value) });
	}

	/**
	 * Every printable ASCII character in `localeCompare` order. The port folds these into a weight
	 * table, so the table has to be the runtime's answer rather than a guess at ICU's.
	 */
	const asciiOrder = [];
	for (let code = 0x20; code <= 0x7e; code++) asciiOrder.push(String.fromCharCode(code));
	asciiOrder.sort((left, right) => left.localeCompare(right));

	/** The collation the sort comparators use. */
	const collation = COLLATION_LISTS.map((names) => ({
		names,
		sorted: [...names].sort((left, right) => left.localeCompare(right)),
	}));

	/** Directory listings for a path prefix. */
	const fileSuggestions = [];
	// Random path operations over a small alphabet: the helpers are hand-ported, so the fixed list
	// above is not the only evidence.
	const PATH_ALPHABET = ["a", "b", "src", "/", ".", "..", "//", "./", "~/", "x.rs", "one", "\\"];
	for (let i = 0; i < 120; i++) {
		const pieces = [];
		const length = 1 + Math.floor(random() * 4);
		for (let j = 0; j < length; j++) {
			pieces.push(PATH_ALPHABET[Math.floor(random() * PATH_ALPHABET.length)]);
		}
		const value = pieces.join("");
		const operation = ["join", "dirname", "basename", "normalize"][i % 4];
		const args = operation === "join" ? [value, PATH_ALPHABET[i % PATH_ALPHABET.length]] : [value];
		const result =
			operation === "join"
				? path.join(...args)
				: operation === "dirname"
					? path.dirname(args[0])
					: operation === "basename"
						? path.basename(args[0])
						: path.normalize(args[0]);
		paths.push({ op: operation, args, result });
	}

	for (const prefix of LISTING_PREFIXES) {
		fileSuggestions.push({ prefix, items: provider["getFileSuggestions"](prefix) });
	}
	for (const prefix of [TREE, `${TREE}/`, `${TREE}/sr`, `${TREE}/order/`]) {
		fileSuggestions.push({
			prefix: `<tree>${prefix.slice(TREE.length)}`,
			items: withTree(provider["getFileSuggestions"](prefix)),
		});
	}

	/**
	 * Fuzzy `@` completion over the fake fd, driven through the public entry point: a line of `@"...`
	 * or `@...` and its cursor. The walks each request ran are recorded so the argv can be checked.
	 */
	const fuzzy = [];
	for (const testCase of FUZZY_CASES) {
		fdCalls.length = 0;
		const line = `${testCase.isQuotedPrefix ? '@"' : "@"}${testCase.query}`;
		const result = await commandsProvider.getSuggestions([line], 0, line.length, {
			force: false,
			signal,
		});
		fuzzy.push({
			line,
			query: testCase.query,
			isQuotedPrefix: testCase.isQuotedPrefix ?? false,
			items: result?.items ?? [],
			prefix: result?.prefix ?? null,
			walks: withTree(fdCalls.map((call) => ({ program: call.program, args: call.args }))),
		});
	}

	/**
	 * The fd match pattern for a query, read from the argv the provider builds, which is the only
	 * way to reach `buildFdPathQuery` from outside the module.
	 */
	// Random `@` queries over the characters the fd pattern escapes, plus separators.
	const FD_ALPHABET = ["s", "r", "c", "/", ".", "*", "+", "?", "(", ")", "[", "]", "{", "}", "|", "^", "$", "\\", " ", "日", "-"];
	for (let i = 0; i < 60; i++) {
		let query = "";
		const length = Math.floor(random() * 6);
		for (let j = 0; j < length; j++) query += FD_ALPHABET[Math.floor(random() * FD_ALPHABET.length)];
		FD_QUERIES.push(query);
	}

	const fdQueries = [];
	for (const query of FD_QUERIES) {
		fdCalls.length = 0;
		const line = `@${query}`;
		await commandsProvider.getSuggestions([line], 0, line.length, { force: false, signal });
		fdQueries.push({
			line,
			walks: withTree(fdCalls.map((call) => call.args)),
		});
	}

	const home = [];
	for (const value of HOME_PATHS) {
		home.push({ path: value, result: withTree(provider["expandHomePath"](value)) });
	}

	const scoring = [];
	for (const testCase of SCORE_CASES) {
		scoring.push({
			...testCase,
			score: provider["scoreEntry"](testCase.path, testCase.query, testCase.isDirectory),
		});
	}

	/** Applied completions. The original takes a UTF-16 cursor; the fixture records bytes. */
	const completions = [];
	for (const testCase of COMPLETION_CASES) {
		const result = provider.applyCompletion(
			testCase.lines,
			testCase.cursorLine,
			testCase.cursorCol,
			testCase.item,
			testCase.prefix,
		);
		completions.push({
			lines: testCase.lines,
			cursorLine: testCase.cursorLine,
			cursorCol: byteCol(testCase.lines, testCase.cursorLine, testCase.cursorCol),
			item: testCase.item,
			prefix: testCase.prefix,
			result: {
				lines: result.lines,
				cursorLine: result.cursorLine,
				cursorCol: byteOffset(
					result.lines[result.cursorLine] ?? "",
					result.cursorCol,
				),
			},
		});
	}

	/** Provider composition: slash commands, arguments, attachments and paths. */
	const suggestions = [];
	for (const testCase of SUGGESTION_CASES) {
		fdCalls.length = 0;
		const lines = testCase.lines.map((line) => line.replaceAll("<tree>", TREE));
		const result = await commandsProvider.getSuggestions(
			lines,
			testCase.cursorLine,
			testCase.cursorCol,
			{ force: testCase.force ?? false, signal },
		);
		suggestions.push({
			lines: testCase.lines,
			cursorLine: testCase.cursorLine,
			cursorCol: byteCol(lines, testCase.cursorLine, testCase.cursorCol),
			force: testCase.force ?? false,
			walks: withTree(fdCalls.map((call) => ({ program: call.program, args: call.args }))),
			result: withTree(result),
		});
	}

	const shouldTrigger = [];
	for (const testCase of SUGGESTION_CASES) {
		const lines = testCase.lines.map((line) => line.replaceAll("<tree>", TREE));
		shouldTrigger.push({
			lines: testCase.lines,
			cursorLine: testCase.cursorLine,
			cursorCol: byteCol(lines, testCase.cursorLine, testCase.cursorCol),
			result: commandsProvider.shouldTriggerFileCompletion(
				lines,
				testCase.cursorLine,
				testCase.cursorCol,
			),
		});
	}

	/** The command rows themselves are visible through `/`, which filters nothing. */

	process.env.HOME = previousHome;

	return {
		tree: TREE,
		separators,
		tokens,
		paths,
		asciiOrder,
		collation,
		fileSuggestions,
		fuzzy,
		fdQueries,
		home,
		scoring,
		completions,
		suggestions,
		shouldTrigger,
	};
}

/** The command list both sides install. Argument completions filter a fixed pair of names. */
export const COMMANDS = [
	{ name: "help", description: "Show help" },
	{
		name: "model",
		description: "Select model",
		argumentHint: "<name>",
		getArgumentCompletions: (prefix) =>
			[
				{ value: "gpt-5", label: "gpt-5", description: "Fast" },
				{ value: "gpt-4o", label: "gpt-4o" },
			].filter((item) => item.value.startsWith(prefix)),
	},
	{ name: "skill:deploy", description: "Deploy" },
	{ name: "skill:destroy" },
	{ value: "quit", label: "quit" },
];

const TOKEN_TEXTS = [
	"",
	"   ",
	"hello",
	"hello ",
	"hello world",
	"hello!",
	"hello.",
	"hello,",
	"hello。",
	"a@b",
	"e-mail@x",
	"src",
	"src/",
	"src/ma",
	"src/main.rs",
	"a/b",
	"a/b/",
	"a/b/c",
	"a/b/c/d",
	"a/b/c/d/e",
	"./src/ma",
	"../src/ma",
	"../../x",
	"~/",
	"~",
	"~/Dev",
	"~/Dev/",
	"~/src/ma",
	"x ~/Dev",
	"/",
	"/usr",
	"/usr/",
	"/usr/lo",
	"/usr/local/bin/x",
	'"a b/c',
	'say "a b/c',
	'@"a b/c',
	'x @"a b/c',
	'a b "src/ma',
	'("a b/c',
	"x \"\"a",
	'"',
	"'a b/c",
	"'src/ma'",
	"(path)",
	"[path]",
	"{path}",
	"<path>",
	"`path`",
	"(src/ma",
	"(@src/ma",
	"`@src/ma",
	"(group)/pa",
	"app/[slug]/pa",
	"[[nested]]",
	"a\\ b/c",
	"src/a\\ b",
	"日本語src/ma",
	"日本語 src/ma",
	"日本語。src/ma",
	"、src/ma",
	"x　src/ma",
	"「src/ma",
	"@日本",
	"日本語@src/ma",
	"src/日本",
	"@",
	"@src",
	"@src/ma",
	'@"',
	'@"src',
	"x@y",
	"(@",
	"`@",
	"(",
	"`",
	"日本語@",
];

const JOIN_ARGS = [
	["/base", "src/"],
	["/base", ""],
	["/base", "sr"],
	["/base", "./"],
	["/base", "../"],
	["./src", "x"],
	["a/b", "../c"],
	["~/x", "y"],
	["/", "x"],
	["/base", "~/"],
	["a//b", "c/"],
	["", "x"],
	["/base", "dir one/", "name"],
];

const DIRNAME_ARGS = [
	"",
	".",
	"x",
	"src/main.rs",
	"/x",
	"//x",
	"/",
	"a/b/",
	"a//b",
	"~/src",
	"src/../x",
];

const BASENAME_ARGS = ["", "/", "x", "src/", "src/main.rs", "a/b/", "//", "~/src/"];

const NORMALIZE_ARGS = [
	"",
	"/",
	"//",
	"a//b",
	"./x",
	"abc/..",
	"a/b/../../c",
	"../../x",
	"/../x",
	"a/./b/",
	"//a//b//",
	"./",
	"../",
];

const COLLATION_LISTS = [
	["_x.txt", "-y.txt", ".z.txt", "0z.txt", "10.txt", "2.txt", "A.txt", "a.txt", "Apple.txt", "apple.txt", "B.txt", "b.txt", "README.md", "src.txt", "file(1).txt", "file_1.txt"],
	["README.md", "src", "test", "Zed", "apple", "Apple", "apple 1", "apple2", "b.txt", "B.txt"],
	["_x", "-y", ".hidden", "0z", "9z", "a.txt", "A.txt"],
];

const LISTING_PREFIXES = [
	"",
	"./",
	"~",
	"~/",
	"sr",
	"src/",
	"src/ma",
	"src/util/",
	"./sr",
	"./src/",
	"~/sr",
	"~/src/",
	"order/",
	"order/a",
	"deep/../",
	"dir one/",
	"@",
	"@src/",
	'@"src/',
	'"src/',
	"@spaced",
	"spaced",
	"B",
	"b",
	"README",
	"nonexistent/",
	"(src/",
	"`src/",
	"@order/",
	"@~/order/",
];

const FUZZY_CASES = [
	{ query: "" },
	{ query: "src" },
	{ query: "src/" },
	{ query: "src/ma" },
	{ query: "src/ma", isQuotedPrefix: true },
	{ query: "main" },
	{ query: "helper" },
	{ query: "dir one/" },
	{ query: "nonexistent/" },
	{ query: "deep" },
	{ query: "nested" },
	{ query: "util/" },
	{ query: "README" },
	{ query: "./src" },
	{ query: "~/src/" },
	{ query: "dir one/", isQuotedPrefix: true },
	{ query: "dir one/ins", isQuotedPrefix: true },
	{ query: "../src" },
	{ query: "." },
	{ query: "deep/nested/" },
];

const FD_QUERIES = [
	"",
	"ma",
	"main.rs",
	"a.b",
	"a+b",
	"a*b",
	"a?b",
	"a(b)",
	"a[b]",
	"a{b}",
	"a|b",
	"a^b$",
	"a\\b",
	"src/ma",
	"src/",
	"src//ma",
	"src/ma/",
	"/src/ma",
	"src/ma/x.rs",
	"a b/c",
	"日本/語",
	"src/日本.rs",
	"src/..",
	"src/./ma",
	"~/src/",
];

const HOME_PATHS = ["~/", "~/x", "~/x/", "~", "a", "src/", "~/a/b"];

const SCORE_CASES = [
	{ path: "src/main.rs", query: "main.rs", isDirectory: false },
	{ path: "src/main.rs", query: "main", isDirectory: false },
	{ path: "src/main.rs", query: "ain", isDirectory: false },
	{ path: "src/main.rs", query: "src", isDirectory: false },
	{ path: "src/main.rs", query: "zzz", isDirectory: false },
	{ path: "src/main.rs", query: "MAIN.RS", isDirectory: false },
	{ path: "src/", query: "src", isDirectory: true },
	{ path: "src/", query: "zzz", isDirectory: true },
	{ path: "dir one/inside.txt", query: "one", isDirectory: false },
	{ path: "dir one/inside.txt", query: "inside", isDirectory: true },
	{ path: "", query: "x", isDirectory: false },
];

const HELP = { value: "help", label: "help", description: "Show help" };
const MAIN = { value: "src/main.rs", label: "main.rs" };
const SRC_DIR = { value: "src/", label: "src/" };

const COMPLETION_CASES = [
	{ lines: ["/he"], cursorLine: 0, cursorCol: 3, item: HELP, prefix: "/he" },
	{ lines: ["  /he"], cursorLine: 0, cursorCol: 5, item: HELP, prefix: "/he" },
	{ lines: ["/he", "rest"], cursorLine: 0, cursorCol: 3, item: HELP, prefix: "/he" },
	{ lines: ["@sr"], cursorLine: 0, cursorCol: 3, item: { value: "@src/main.rs", label: "main.rs" }, prefix: "@sr" },
	{ lines: ["@sr"], cursorLine: 0, cursorCol: 3, item: { value: "@src/", label: "src/" }, prefix: "@sr" },
	{ lines: ['@"sr'], cursorLine: 0, cursorCol: 4, item: { value: '@"src/main.rs"', label: "main.rs" }, prefix: '@"sr' },
	{ lines: ['@"src/"'], cursorLine: 0, cursorCol: 6, item: { value: '@"src/"', label: "src/" }, prefix: '@"src/' },
	{ lines: ['@"src/"'], cursorLine: 0, cursorCol: 6, item: { value: '@"src/main.rs"', label: "main.rs" }, prefix: '@"src/' },
	{ lines: ["see src/ma"], cursorLine: 0, cursorCol: 10, item: MAIN, prefix: "src/ma" },
	{ lines: ["see src/ma now"], cursorLine: 0, cursorCol: 10, item: MAIN, prefix: "src/ma" },
	{ lines: ["/model gp"], cursorLine: 0, cursorCol: 9, item: { value: "gpt-5", label: "gpt-5" }, prefix: "gp" },
	{ lines: ["日本語 src/ma"], cursorLine: 0, cursorCol: 10, item: MAIN, prefix: "src/ma" },
	{ lines: ["日本語 @sr"], cursorLine: 0, cursorCol: 7, item: { value: "@src/", label: "src/" }, prefix: "@sr" },
	{ lines: [""], cursorLine: 0, cursorCol: 0, item: MAIN, prefix: "" },
	{ lines: ["src/"], cursorLine: 0, cursorCol: 4, item: SRC_DIR, prefix: "src/" },
];

const SUGGESTION_CASES = [
	{ lines: ["/"], cursorLine: 0, cursorCol: 1 },
	{ lines: ["/m"], cursorLine: 0, cursorCol: 2 },
	{ lines: ["/mo"], cursorLine: 0, cursorCol: 3 },
	{ lines: ["/deploy"], cursorLine: 0, cursorCol: 7 },
	{ lines: ["/skill"], cursorLine: 0, cursorCol: 6 },
	{ lines: ["/skill:d"], cursorLine: 0, cursorCol: 9 },
	{ lines: ["/quit"], cursorLine: 0, cursorCol: 5 },
	{ lines: ["/model "], cursorLine: 0, cursorCol: 7 },
	{ lines: ["/model g"], cursorLine: 0, cursorCol: 8 },
	{ lines: ["/model gp"], cursorLine: 0, cursorCol: 9 },
	{ lines: ["/nope"], cursorLine: 0, cursorCol: 5 },
	{ lines: ["  /he"], cursorLine: 0, cursorCol: 5 },
	{ lines: ["<tree>/"], cursorLine: 0, cursorCol: TREE.length + 1, force: true },
	{ lines: ["<tree>/sr"], cursorLine: 0, cursorCol: TREE.length + 3, force: true },
	{ lines: ["<tree>/order/"], cursorLine: 0, cursorCol: TREE.length + 7, force: true },
	{ lines: ["@"], cursorLine: 0, cursorCol: 1 },
	{ lines: ["@ma"], cursorLine: 0, cursorCol: 3 },
	{ lines: ["@src/ma"], cursorLine: 0, cursorCol: 7 },
	{ lines: ['@"src/ma'], cursorLine: 0, cursorCol: 8 },
	{ lines: ["src/"], cursorLine: 0, cursorCol: 4 },
	{ lines: ["src/ma"], cursorLine: 0, cursorCol: 6 },
	{ lines: ["hello "], cursorLine: 0, cursorCol: 6 },
	{ lines: ["hello"], cursorLine: 0, cursorCol: 5 },
	{ lines: [""], cursorLine: 0, cursorCol: 0 },
	{ lines: [""], cursorLine: 0, cursorCol: 0, force: true },
	{ lines: ["hello"], cursorLine: 0, cursorCol: 5, force: true },
	{ lines: ["hello", "src/"], cursorLine: 1, cursorCol: 4 },
	{ lines: ["日本語 src/"], cursorLine: 0, cursorCol: 8 },
	{ lines: ["日本語@src/"], cursorLine: 0, cursorCol: 9 },
	{ lines: ["日本語。src/"], cursorLine: 0, cursorCol: 9 },
];
