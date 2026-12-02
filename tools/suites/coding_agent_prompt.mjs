// The prompt layer: source info, the built-in slash commands, and the system prompt text.
//
// The system prompt is a long string a model reads, so every case records it whole rather than a
// digest, and the ordered section list beside it. The sections are what a mid-conversation update
// patches, so their order and their diff are recorded too.
//
//   node tools/gen-golden.mjs coding_agent_prompt crates/dpi-coding-agent/tests/fixtures/coding_agent_prompt.json

import { registerHooks } from "node:module";
import { existsSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const ROOT = "/home/malachi/pi";

const PACKAGES = {
	"@earendil-works/pi-ai": `${ROOT}/packages/ai/src`,
	"@earendil-works/pi-agent-core": `${ROOT}/packages/agent/src`,
	"@earendil-works/pi-schema": `${ROOT}/packages/schema/src`,
	"@earendil-works/pi-mcp": `${ROOT}/packages/mcp/src`,
	"@earendil-works/pi-telemetry": `${ROOT}/packages/telemetry/src`,
	"@earendil-works/pi-tui": `${ROOT}/packages/tui/src`,
	"@earendil-works/pi-codemode": `${ROOT}/packages/codemode/src`,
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

const CONFIG = await import(`${ROOT}/packages/coding-agent/src/config.ts`);
const SOURCE_INFO = await import(`${ROOT}/packages/coding-agent/src/core/source-info.ts`);
const SLASH = await import(`${ROOT}/packages/coding-agent/src/core/slash-commands.ts`);
const SYSTEM_PROMPT = await import(`${ROOT}/packages/coding-agent/src/core/system-prompt.ts`);
const SKILLS = await import(`${ROOT}/packages/coding-agent/src/core/skills.ts`);

const text = (value) => (value === undefined ? null : value);
const sectionsOf = (sections) => (sections ? Object.entries(sections) : []);

// --- source info ---------------------------------------------------------------------------

const syntheticPaths = [
	"builtin:read",
	"builtin:",
	"builtin:mcp/server",
	"<inline:x>",
	"<inline:>",
	"<>",
	"<:x>",
	"<sdk:resource:1>",
	"<a:b:c>",
	"<unterminated",
	"plain/path.ts",
	"/etc/hosts",
	"/nonexistent/pi/x",
	"",
];

// Only absolute paths: `getResourcePathKey` resolves a relative path against `process.cwd()`, which
// would record this generator's directory rather than a property of the port. The relative case is
// covered by the port's own unit test instead, which asserts the key is the comparison key of
// `canonicalize_path`.
const resourcePaths = [
	...syntheticPaths.filter((path) => path !== "" && !path.startsWith("/") && path.includes(":")),
	"/home/malachi/pi/packages/coding-agent/package.json",
	"/home/malachi/pi/packages/coding-agent/src/../package.json",
	"/etc/hosts",
	"/nonexistent/pi/x",
	"/NONEXISTENT/Pi/X",
];

const platformKeys = (path) => {
	const keys = {};
	const original = process.platform;
	try {
		for (const platform of ["linux", "win32"]) {
			Object.defineProperty(process, "platform", { value: platform, configurable: true });
			keys[platform === "win32" ? "windows" : "posix"] = SOURCE_INFO.getResourcePathKey(path);
		}
	} finally {
		Object.defineProperty(process, "platform", { value: original, configurable: true });
	}
	return keys;
};

const sourceInfo = {
	packageDir: CONFIG.getPackageDir(),
	docs: {
		readme: CONFIG.getReadmePath(),
		docs: CONFIG.getDocsPath(),
		examples: CONFIG.getExamplesPath(),
	},
	syntheticSource: syntheticPaths.map((path) => ({
		path,
		source: text(SOURCE_INFO.getSyntheticPathSource(path)),
		isSynthetic: SOURCE_INFO.isSyntheticPath(path),
	})),
	resourceKeys: resourcePaths.map((path) => ({ path, ...platformKeys(path) })),
	packageKeys: [
		{ source: "builtin", scope: "user" },
		{ source: "npm:@a/b", scope: "project" },
		{ source: 'quote"and\\backslash', scope: "temporary" },
		{ source: "üñïcode", scope: "user" },
	].map((identity) => ({ ...identity, key: SOURCE_INFO.getSourcePackageKey(identity) })),
	synthetic: [
		{ path: "builtin:read", options: { source: "builtin" } },
		{ path: "<inline:x>", options: { source: "sdk", scope: "project", origin: "package" } },
		{
			path: "<inline:y>",
			options: {
				source: "local",
				scope: "user",
				origin: "top-level",
				baseDir: "/base/dir",
				changelogPath: "/base/CHANGELOG.md",
			},
		},
		{ path: "<inline:z>", options: { source: "local", changelogPath: "" } },
		{ path: "builtin:x", options: { source: "builtin", baseDir: "" } },
	].map(({ path, options }) => ({
		path,
		options,
		info: SOURCE_INFO.createSyntheticSourceInfo(path, options),
	})),
	created: [
		{
			path: "/pkg/a/extension.ts",
			metadata: {
				source: "npm:@a/b",
				scope: "project",
				origin: "package",
				baseDir: "/pkg/a",
				changelogPath: "/pkg/a/CHANGELOG.md",
				packageRoot: "/pkg/a",
			},
		},
		{
			path: "/pkg/b/extension.ts",
			metadata: { source: "local", scope: "user", origin: "top-level", baseDir: "/pkg/b" },
		},
		{
			path: "/pkg/c/extension.ts",
			metadata: {
				source: "local",
				scope: "temporary",
				origin: "top-level",
				changelogPath: "",
			},
		},
	].map(({ path, metadata }) => ({ path, metadata, info: SOURCE_INFO.createSourceInfo(path, metadata) })),
};

// --- slash commands ------------------------------------------------------------------------

const slashCommands = {
	appName: CONFIG.APP_NAME,
	commands: SLASH.BUILTIN_SLASH_COMMANDS.map((command) => ({
		name: command.name,
		description: command.description,
		argumentHint: text(command.argumentHint),
	})),
};

// --- system prompt -------------------------------------------------------------------------

const skills = [
	{
		name: "alpha",
		description: "Use for alpha tasks",
		filePath: "/skills/alpha/SKILL.md",
		baseDir: "/skills/alpha",
		sourceInfo: SOURCE_INFO.createSyntheticSourceInfo("<inline:alpha>", { source: "sdk" }),
		disableModelInvocation: false,
	},
	{
		name: "beta & <gamma>",
		description: 'Quotes " and \' apostrophes',
		filePath: "/skills/beta/SKILL.md",
		baseDir: "/skills/beta",
		sourceInfo: SOURCE_INFO.createSyntheticSourceInfo("<inline:beta>", { source: "sdk" }),
		disableModelInvocation: false,
	},
	{
		name: "hidden",
		description: "Only reachable explicitly",
		filePath: "/skills/hidden/SKILL.md",
		baseDir: "/skills/hidden",
		sourceInfo: SOURCE_INFO.createSyntheticSourceInfo("<inline:hidden>", { source: "sdk" }),
		disableModelInvocation: true,
	},
];

const promptOptions = {
	"cwd only": { cwd: "/work" },
	"default tools with snippets": {
		cwd: "/work/project",
		toolSnippets: {
			read: "Read a file",
			bash: "Run a command",
			edit: "Edit a file",
			write: "Write a file",
		},
		toolGuidelines: {
			read: ["Read before you edit", "Use absolute paths"],
			bash: ["Prefer one command over many"],
			edit: [],
			write: ["Do not create files the user did not ask for"],
		},
	},
	"guideline deduplication": {
		cwd: "/work",
		selectedTools: ["read", "bash"],
		toolSnippets: { read: "Read a file", bash: "Run a command" },
		toolGuidelines: {
			read: ["Read before you edit", "Read before you edit", "  Read before you edit  ", ""],
			bash: ["Read before you edit", "Prefer one command over many"],
		},
		promptGuidelines: ["Prefer one command over many", "   ", "Show file paths clearly when working with files"],
	},
	"explicit tool selection": {
		cwd: "/work",
		selectedTools: ["read", "grep", "find", "ls"],
		toolSnippets: { read: "Read a file", grep: "Search contents", find: "Find files", ls: "List files" },
	},
	"no tools": { cwd: "/work", selectedTools: [], hiddenTools: ["read"] },
	"hidden tools": {
		cwd: "/work",
		selectedTools: ["read", "bash", "edit", "write"],
		hiddenTools: ["bash"],
		toolSnippets: { read: "Read a file", bash: "Run a command", edit: "Edit a file", write: "Write a file" },
		toolGuidelines: { read: ["Read before you edit"], bash: ["Bash only"] },
	},
	"empty snippet is not listed": {
		cwd: "/work",
		toolSnippets: { read: "", bash: "Run a command" },
	},
	"powershell only": {
		cwd: "C:\\work",
		selectedTools: ["powershell"],
		toolSnippets: { powershell: "Run a PowerShell command" },
	},
	"bash and powershell": {
		cwd: "/work",
		selectedTools: ["bash", "powershell"],
		toolSnippets: { bash: "Run a command", powershell: "Run a PowerShell command" },
	},
	"bash with grep": {
		cwd: "/work",
		selectedTools: ["bash", "grep"],
		toolSnippets: { bash: "Run a command", grep: "Search contents" },
	},
	"append only": { cwd: "/work", appendSystemPrompt: "Be careful with production data." },
	"context files": {
		cwd: "/work",
		contextFiles: [
			{ path: "/work/AGENTS.md", content: "Rule one." },
			{ path: "/work/sub/AGENTS.md", content: "Rule two.\n\nRule three." },
		],
	},
	"skills with a reader": {
		cwd: "/work",
		toolSnippets: { read: "Read a file" },
		skills,
	},
	"skills with bash as reader": {
		cwd: "/work",
		selectedTools: ["bash"],
		toolSnippets: { bash: "Run a command" },
		skills,
	},
	"skills read through a hidden reader": {
		cwd: "/work",
		selectedTools: ["read", "bash"],
		hiddenTools: ["read", "bash"],
		skills,
	},
	"skills without a reader": {
		cwd: "/work",
		selectedTools: ["edit"],
		toolSnippets: { edit: "Edit a file" },
		skills,
	},
	"skills all hidden": {
		cwd: "/work",
		skills: [skills[2]],
	},
	"custom prompt": {
		cwd: "/work",
		customPrompt: "You are a terse reviewer.",
		toolSnippets: { read: "Read a file" },
		toolGuidelines: { read: ["Read before you edit"] },
		appendSystemPrompt: "Appended.",
	},
	"empty custom prompt falls back": { cwd: "/work", customPrompt: "" },
	"custom sections": {
		cwd: "/work",
		sections: { extra: "Extra content", second: "<already tagged>" },
	},
	"custom section overrides a default": {
		cwd: "/work",
		sections: { tools: "Replaced tool list", cwd: "/replaced" },
	},
	"empty custom section is skipped": { cwd: "/work", sections: { empty: "" } },
	"section name with digits and dashes": {
		cwd: "/work",
		sections: { "a1_b-2": "kept" },
	},
	"everything": {
		cwd: "/work/π",
		selectedTools: ["read", "bash", "edit", "write"],
		hiddenTools: [],
		toolSnippets: { read: "Read a file", bash: "Run a command", edit: "Edit a file", write: "Write a file" },
		toolGuidelines: { read: ["Read before you edit"], bash: ["Prefer one command over many"] },
		promptGuidelines: ["Ask before destructive actions"],
		appendSystemPrompt: "Extra instruction.",
		sections: { notes: "Project notes" },
		contextFiles: [{ path: "/work/AGENTS.md", content: "Rule one." }],
		skills: [skills[0]],
	},
};

/**
 * The fixture's shape for an option object.
 *
 * The three record-valued members become pair lists, because the Rust test parses the fixture with
 * `serde_json`, whose object maps are sorted: a pair list is the only way to carry the order the
 * original iterates. `sections` is where that order is observable (a new section is appended).
 */
function encodeOptions(options) {
	const encoded = { ...options };
	for (const name of ["toolSnippets", "toolGuidelines", "sections"]) {
		if (options[name]) encoded[name] = Object.entries(options[name]);
	}
	return encoded;
}

const cases = Object.entries(promptOptions).map(([name, options]) => {
	const prompt = SYSTEM_PROMPT.buildSystemPrompt(options);
	const state = SYSTEM_PROMPT.buildSystemPromptState(options);
	return {
		name,
		options: encodeOptions(options),
		prompt,
		sections: sectionsOf(state.sections),
		state: { content: state.content, sections: sectionsOf(state.sections) },
	};
});

const forced = [
	{ name: "forced", options: { cwd: "/work", forceSystemPrompt: "Forced prompt." } },
	{ name: "forced empty", options: { cwd: "/work", forceSystemPrompt: "" } },
	{
		name: "forced wins over a custom prompt",
		options: { cwd: "/work", customPrompt: "Custom.", forceSystemPrompt: "Forced." },
	},
].map(({ name, options }) => {
	const state = SYSTEM_PROMPT.buildSystemPromptState(options);
	return {
		name,
		options: encodeOptions(options),
		prompt: SYSTEM_PROMPT.buildSystemPrompt(options),
		state: { content: state.content, sections: sectionsOf(state.sections) },
	};
});

const invalid = [
	{ sections: { "1bad": "x" } },
	{ sections: { Pre: "x" } },
	{ sections: { "a b": "x" } },
	{ sections: { "": "x" } },
	{ sections: { "ok-name": "x", preamble: "x" } },
	{ sections: { "bad name": "x", "2bad": "x" } },
	{ sections: { "2bad": "x", "bad name": "x" } },
	{ sections: { "trailing\nnewline": "x" } },
	{ sections: { "ünicode": "x" } },
].map(({ sections }) => {
	let error = null;
	try {
		SYSTEM_PROMPT.buildSystemPromptSections({ cwd: "/work", sections });
	} catch (thrown) {
		error = thrown.message;
	}
	return { sections: Object.entries(sections), error };
});

const diffCases = [
	{
		name: "unchanged",
		previous: { preamble: "A", tools: "B" },
		current: { preamble: "A", tools: "B" },
	},
	{
		name: "one changed",
		previous: { preamble: "A", tools: "B" },
		current: { preamble: "A", tools: "B2", cwd: "C" },
	},
	{
		name: "one removed",
		previous: { preamble: "A", addendum: "X" },
		current: { preamble: "A" },
	},
	{
		name: "null in previous",
		previous: { preamble: "A", skills: null },
		current: { preamble: "A", skills: "S" },
	},
	{
		name: "reordered but equal",
		previous: { a: "1", b: "2" },
		current: { b: "2", a: "1" },
	},
	{
		name: "added and removed",
		previous: { a: "1", gone: "x" },
		current: { a: "2", added: "y" },
	},
].map(({ name, previous, current }) => {
	const patch = SYSTEM_PROMPT.diffSystemPromptSections(previous, current);
	return {
		name,
		previous: Object.entries(previous),
		current: Object.entries(current),
		patch: patch ? Object.entries(patch) : null,
	};
});

const normalized = Object.entries(promptOptions).map(([name, options]) => {
	const shape = SYSTEM_PROMPT.normalizeBuildSystemPromptOptions(options);
	return {
		name,
		options: encodeOptions(options),
		normalized: {
			...shape,
			toolSnippets: Object.entries(shape.toolSnippets),
			toolGuidelines: Object.entries(shape.toolGuidelines),
			sections: Object.entries(shape.sections),
			contextFiles: shape.contextFiles.map((file) => ({ path: file.path, content: file.content })),
			skills: shape.skills.map(({ name, description, filePath, disableModelInvocation }) => ({
				name,
				description,
				filePath,
				disableModelInvocation,
			})),
		},
	};
});

const skillPrompt = [
	{ name: "visible", input: skills, fileReadTool: "read" },
	{ name: "bash reader", input: skills, fileReadTool: "bash" },
	{ name: "indirect reader", input: skills, fileReadTool: "indirect" },
	{ name: "all hidden", input: [skills[2]], fileReadTool: "read" },
	{ name: "empty", input: [], fileReadTool: "read" },
].map(({ name, input, fileReadTool }) => ({
	name,
	input: input.map(({ name, description, filePath, disableModelInvocation }) => ({
		name,
		description,
		filePath,
		disableModelInvocation,
	})),
	fileReadTool,
	text: SKILLS.formatSkillsForPrompt(input, fileReadTool),
}));

export async function generate() {
	return {
		packageDir: sourceInfo.packageDir,
		docs: sourceInfo.docs,
		sourceInfo: {
			syntheticSource: sourceInfo.syntheticSource,
			resourceKeys: sourceInfo.resourceKeys,
			packageKeys: sourceInfo.packageKeys,
			synthetic: sourceInfo.synthetic,
			created: sourceInfo.created,
		},
		slashCommands,
		systemPrompt: {
			cases,
			forced,
			invalid,
			diffs: diffCases,
			normalized,
			skillPrompt,
		},
	};
}
