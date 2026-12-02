// Golden values for `cli/args.ts`: the argument parse and the help text.
//
// The parse is the user's first contact with the program, so every flag is recorded rather than the
// ones that look interesting: an argv array in, the parsed `Args` out, plus the diagnostics the parse
// collected. The cases are chosen for the rules that are easy to get wrong rather than for coverage
// by name:
//
//   1. **A value that looks like a flag.** `--mode --json` is an error, not json output; `--name`
//      with nothing after it is an error, while `--provider` with nothing after it is silently
//      absent. The two differ because the original writes them differently, and a port that
//      normalizes them changes what the user is told.
//   2. **`-p` eats its argument.** `-p hello` makes `hello` a message, but `-p @a.txt` does not, and
//      `-p -x` does not. `---weird` is taken as a message because of the `---` case.
//   3. **Unknown flags become extension flags.** `--plan`, `--plan=value`, `--plan value` produce
//      three different map entries, and the value is only taken when it does not start with `-` or
//      `@`.
//   4. **`--` and `@`.** Everything after `--` is a message or a file, in order, and `@` means the
//      same thing before it.
//   5. **`--tools` validation.** A mixed list is an error whose message names the flag; a bad
//      `+pattern` entry is an error too, and neither is stored.
//
// The help text is recorded twice: with colour off (what a piped run prints) and with `FORCE_COLOR=1`
// (what a terminal prints), because `chalk.bold` is a decision the port has to make per stream. Each
// is captured in a child process, since `chalk` decides its level when it is imported.
//
// Usage: node tools/gen-golden.mjs coding_agent_cli_args \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_cli_args.json

import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, writeFileSync } from "node:fs";
import { registerHooks } from "node:module";

import { registerBrandedAppConstants } from "./brand-harness.mjs";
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

registerBrandedAppConstants();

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

const ARGS_MODULE = `${REPOSITORY_ROOT}/packages/coding-agent/src/cli/args.ts`;

/** The members `parseArgs` can set, in the order the interface declares them. */
const KEYS = [
	"provider",
	"model",
	"apiKey",
	"systemPrompt",
	"appendSystemPrompt",
	"thinking",
	"continue",
	"resume",
	"help",
	"version",
	"mode",
	"name",
	"noSession",
	"session",
	"sessionId",
	"fork",
	"sessionDir",
	"models",
	"tools",
	"excludeTools",
	"noTools",
	"noBuiltinTools",
	"extensions",
	"noExtensions",
	"noMcp",
	"print",
	"export",
	"noSkills",
	"skills",
	"promptTemplates",
	"noPromptTemplates",
	"themes",
	"useTheme",
	"noThemes",
	"noContextFiles",
	"listModels",
	"offline",
	"tuiMode",
	"verbose",
	"projectTrustOverride",
];

/** The parsed value as JSON, with `undefined` written as `null` so absence is explicit. */
function normalize(result) {
	const out = {};
	for (const key of KEYS) out[key] = result[key] === undefined ? null : result[key];
	out.messages = result.messages;
	out.fileArgs = result.fileArgs;
	// A `Map` keeps insertion order, which is what an extension reading its flags sees.
	out.unknownFlags = [...result.unknownFlags.entries()];
	out.diagnostics = result.diagnostics;
	return out;
}

const PARSE_CASES = [
	{ label: "empty", argv: [] },
	{ label: "help and version shorthands", argv: ["-h", "-v"] },
	{ label: "mode text", argv: ["--mode", "text"] },
	{ label: "mode json", argv: ["--mode", "json"] },
	{ label: "mode rpc", argv: ["--mode", "rpc"] },
	{ label: "mode missing its value", argv: ["--mode"] },
	{ label: "mode followed by a flag", argv: ["--mode", "--json"] },
	{ label: "mode invalid", argv: ["--mode", "yaml"] },
	{ label: "continue and resume", argv: ["-c", "--resume"] },
	{ label: "provider and model", argv: ["--provider", "openai", "--model", "gpt-6.2-sol"] },
	{ label: "provider without a value", argv: ["--provider"] },
	{ label: "model without a value", argv: ["--model"] },
	{ label: "api key", argv: ["--api-key", "sk-test"] },
	{ label: "system prompt", argv: ["--system-prompt", "be terse"] },
	{
		label: "appended system prompts accumulate",
		argv: ["--append-system-prompt", "one", "--append-system-prompt", "two"],
	},
	{ label: "name", argv: ["-n", "  refactor  "] },
	{ label: "name without a value", argv: ["--name"] },
	{ label: "no session", argv: ["--no-session"] },
	{
		label: "session targets",
		argv: [
			"--session",
			"/tmp/s.jsonl",
			"--session-id",
			"abc",
			"--fork",
			"def",
			"--session-dir",
			"/tmp/sessions",
		],
	},
	{ label: "models split and trimmed", argv: ["--models", " a, b ,,c "] },
	{ label: "models empty", argv: ["--models", "  "] },
	{ label: "no tools", argv: ["-nt", "-nbt"] },
	{ label: "tools allowlist", argv: ["--tools", "read,grep"] },
	{ label: "tools modifiers", argv: ["-t", "+grep,-bash"] },
	{ label: "tools mixed is refused", argv: ["--tools", "read,+grep"] },
	{ label: "tools modifier with a pattern is refused", argv: ["--tools", "+re*"] },
	{ label: "exclude tools", argv: ["-xt", "bash, mcp__radius__*"] },
	{ label: "thinking valid", argv: ["--thinking", "xhigh"] },
	{ label: "thinking invalid", argv: ["--thinking", "extreme"] },
	{ label: "print takes a following prompt", argv: ["-p", "hello"] },
	{ label: "print does not take a flag", argv: ["-p", "--mode", "json"] },
	{ label: "print does not take a file", argv: ["-p", "@prompt.md"] },
	{ label: "print takes a triple dash token", argv: ["-p", "---weird"] },
	{ label: "print takes nothing", argv: ["--print"] },
	{ label: "export", argv: ["--export", "session.jsonl", "out.html"] },
	{ label: "extensions accumulate", argv: ["-e", "a.ts", "--extension", "builtin:plan"] },
	{ label: "extension discovery switches", argv: ["-ne", "--no-mcp"] },
	{ label: "skill paths", argv: ["--skill", "a", "--skill", "b"] },
	{ label: "prompt template paths", argv: ["--prompt-template", "a.md", "--prompt-template", "b"] },
	{ label: "themes", argv: ["--theme", "t1", "--theme", "t2"] },
	{ label: "use theme", argv: ["--use-theme", "dark/blue"] },
	{ label: "use theme missing", argv: ["--use-theme"] },
	{ label: "use theme followed by a flag", argv: ["--use-theme", "--verbose"] },
	{ label: "resource switches", argv: ["-ns", "-np", "--no-themes", "-nc"] },
	{ label: "list models with a search", argv: ["--list-models", "sonnet"] },
	{ label: "list models without a search", argv: ["--list-models"] },
	{ label: "list models before a flag", argv: ["--list-models", "--verbose"] },
	{ label: "list models before a file", argv: ["--list-models", "@a.txt"] },
	{ label: "tui mode regular", argv: ["--tui-mode", "regular"] },
	{ label: "tui mode fullscreen", argv: ["--tui-mode", "fullscreen"] },
	{ label: "tui mode missing", argv: ["--tui-mode"] },
	{ label: "tui mode invalid", argv: ["--tui-mode", "wide"] },
	{ label: "tui mode followed by a flag", argv: ["--tui-mode", "--verbose"] },
	{ label: "verbosity and trust", argv: ["--verbose", "-a", "-na", "--offline"] },
	{ label: "unknown flag alone", argv: ["--plan"] },
	{ label: "unknown flag with a value", argv: ["--plan", "value"] },
	{ label: "unknown flag with equals", argv: ["--plan=a=b"] },
	{ label: "unknown flag before a flag", argv: ["--plan", "--verbose"] },
	{ label: "unknown flag before a file", argv: ["--plan", "@f.md"] },
	{ label: "unknown short option", argv: ["-z"] },
	{ label: "files and messages", argv: ["@a.png", "hello", "@b.md", "world"] },
	{ label: "double dash", argv: ["--", "@a.png", "-not-a-flag", "hello"] },
	{ label: "double dash first", argv: ["--", "hello"] },
	{ label: "messages only", argv: ["one", "two", "three"] },
	{
		label: "everything at once",
		argv: [
			"--provider",
			"anthropic",
			"--model",
			"sonnet:high",
			"--thinking",
			"low",
			"--mode",
			"json",
			"-p",
			"summarize @a.txt",
			"@image.png",
			"--plan",
			"--tui-mode",
			"regular",
			"--",
			"-literal",
		],
	},
	{ label: "empty string argument", argv: [""] },
];

const SESSION_NAMES = ["  refactor  ", "", "   ", "a", "\t named \n"];

const THINKING_LEVELS = [
	"off",
	"minimal",
	"low",
	"medium",
	"high",
	"xhigh",
	"max",
	"none",
	"OFF",
	"",
	" off",
	"maximal",
];

const EXTENSION_FLAGS = {
	none: [],
	three: [
		{ name: "plan", type: "boolean", extensionPath: "/ext/plan.ts" },
		{ name: "plan-mode", description: "Start in plan mode", type: "boolean", extensionPath: "/ext/plan.ts" },
		{
			name: "plan-file",
			description: "The plan file to write",
			type: "string",
			default: "PLAN.md",
			extensionPath: "/ext/plan.ts",
		},
		// The name is longer than the pad width, so `padEnd` adds nothing.
		{ name: "a-very-long-extension-flag-name", type: "string", extensionPath: "/ext/long.ts" },
	],
};

/** Writes the child script once and returns its path. */
function captureScript() {
	const dir = mkdtempSync(join(tmpdir(), "pi-help-capture-"));
	const path = join(dir, "capture.mjs");
	writeFileSync(
		path,
		`import { readFileSync } from "node:fs";
import { existsSync } from "node:fs";
import { registerHooks } from "node:module";

import { registerBrandedAppConstants } from ${JSON.stringify(join(import.meta.dirname, "brand-harness.mjs"))};

const REPOSITORY_ROOT = ${JSON.stringify(REPOSITORY_ROOT)};
const PACKAGES = ${JSON.stringify(PACKAGES)};

function resolveSource(specifier) {
	for (const [name, dir] of Object.entries(PACKAGES)) {
		if (specifier === name) {
			for (const candidate of [\`\${dir}/index.ts\`, \`\${dir}/index.tsx\`]) {
				if (existsSync(candidate)) return candidate;
			}
			continue;
		}
		if (specifier.startsWith(\`\${name}/\`)) {
			const sub = specifier.slice(name.length + 1).replace(/^dist\\//, "").replace(/\\.js$/, "");
			for (const candidate of [\`\${dir}/\${sub}.ts\`, \`\${dir}/\${sub}/index.ts\`, \`\${dir}/\${sub}.tsx\`]) {
				if (existsSync(candidate)) return candidate;
			}
		}
	}
	return undefined;
}

registerBrandedAppConstants();

registerHooks({
	resolve(specifier, context, nextResolve) {
		const found = resolveSource(specifier);
		if (found) return { url: \`file://\${found}\`, shortCircuit: true };
		return nextResolve(specifier, context);
	},
});

const flags = JSON.parse(readFileSync(0, "utf-8"));
const logged = [];
const original = console.log;
console.log = (...args) => logged.push(args.join(" "));
const args = await import(${JSON.stringify(ARGS_MODULE)});
args.printHelp(flags);
console.log = original;
process.stdout.write(JSON.stringify(logged.join("\\n")));
`,
	);
	return path;
}

/** Runs the capture script with a fixed colour environment. */
function captureHelp(script, flags, color) {
	const env = { ...process.env, FORCE_COLOR: color ? "1" : "0" };
	delete env.NO_COLOR;
	if (!color) env.NO_COLOR = "1";
	const result = spawnSync(process.execPath, [script], {
		input: JSON.stringify(flags),
		env,
		encoding: "utf-8",
	});
	if (result.status !== 0) throw new Error(`help capture failed: ${result.stderr}`);
	return JSON.parse(result.stdout);
}

export async function generate() {
	const { parseArgs, normalizeSessionName, isValidThinkingLevel } = await import(ARGS_MODULE);

	const parseCases = PARSE_CASES.map(({ label, argv }) => ({
		label,
		argv,
		result: normalize(parseArgs(argv)),
	}));

	const sessionNames = SESSION_NAMES.map((input) => ({
		input,
		normalized: normalizeSessionName(input) ?? null,
	}));

	const thinkingLevels = THINKING_LEVELS.map((level) => ({
		level,
		valid: isValidThinkingLevel(level),
	}));

	const script = captureScript();
	const help = {
		none: captureHelp(script, EXTENSION_FLAGS.none, false),
		three: captureHelp(script, EXTENSION_FLAGS.three, false),
		// `chalk.bold` writes `ESC[1m` … `ESC[22m`; the pinned colour makes the decision observable
		// rather than dependent on whether the generator's stdout is a terminal.
		colored: captureHelp(script, EXTENSION_FLAGS.none, true),
		coloredThree: captureHelp(script, EXTENSION_FLAGS.three, true),
	};

	return {
		parse: parseCases,
		sessionNames,
		thinkingLevels,
		extensionFlags: EXTENSION_FLAGS,
		help,
	};
}
