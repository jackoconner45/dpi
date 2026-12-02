// Golden byte streams for the CLI's non-interactive surfaces.
//
// Every value here is what the original TypeScript prints, recorded by running it: this suite spawns
// `packages/coding-agent/src/cli.ts` (Node strips the types, no build step) once per scenario and
// records stdout, stderr and the exit code unchanged. The Rust test
// (`crates/dpi-coding-agent/tests/coding_agent_cli_golden.rs`) runs the ported binary with the same
// arguments, cwd and environment and compares all three.
//
// What is covered, and why each scenario is deterministic:
//
//   * `--help` with and without extension-registered flags. The second form is the section whose
//     `padEnd(30)` and `<value>` suffix a plausible port drops.
//   * `--version`.
//   * `--list-models`, its fuzzy search, a search with no match, and the empty catalogue. The
//     providers come from a `models.json` in the temporary agent directory, which also exercises
//     `localeCompare` ordering (case, `-` against `_`, a non-ASCII id) and the token-count column.
//   * `config --help` and every `pi install|remove|uninstall|update|list --help`.
//   * The package and auth refusal paths that need neither the network nor npm: a missing source, an
//     unknown option, an unknown provider, an API key printed from `models.json`, a bearer token
//     asked of an API-key provider, an ambiguous print, and `auth check` for a known and an unknown
//     provider.
//   * `--export` of a fixed session file: the line it prints, and the HTML it writes (recorded whole,
//     with the temporary root replaced by `<root>`).
//
// `env` is built from nothing rather than inherited: a developer's own `ANTHROPIC_API_KEY` or
// `PI_CODING_AGENT_DIR` would otherwise change what "available models" means and the recording would
// not be reproducible. `PI_OFFLINE=1` keeps every startup network operation off.
//
// The child process resolves the workspace packages through a hook written into the temporary tree
// (the same mapping the other suites register in-process), so a checkout without any `dist/` runs.
//
// Usage:
//   node tools/suites/coding_agent_cli_golden.mjs > \
//     crates/dpi-coding-agent/tests/fixtures/coding_agent_cli_golden.json

import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { brandText } from "../brand.mjs";

const REPOSITORY_ROOT = "/home/malachi/pi";
const CLI = `${REPOSITORY_ROOT}/packages/coding-agent/src/cli.ts`;

const PACKAGES = {
	"@earendil-works/pi-ai": `${REPOSITORY_ROOT}/packages/ai/src`,
	"@earendil-works/pi-agent-core": `${REPOSITORY_ROOT}/packages/agent/src`,
	"@earendil-works/pi-schema": `${REPOSITORY_ROOT}/packages/schema/src`,
	"@earendil-works/pi-mcp": `${REPOSITORY_ROOT}/packages/mcp/src`,
	"@earendil-works/pi-telemetry": `${REPOSITORY_ROOT}/packages/telemetry/src`,
	"@earendil-works/pi-tui": `${REPOSITORY_ROOT}/packages/tui/src`,
	"@earendil-works/pi-codemode": `${REPOSITORY_ROOT}/packages/codemode/src`,
};

const ROOT = mkdtempSync(join(tmpdir(), "pi-cli-golden-"));
const HOME = join(ROOT, "home");
const PROJECT = join(ROOT, "project");
const AGENT = join(ROOT, "agent");
const EMPTY_AGENT = join(ROOT, "agent-empty");

function write(path, text) {
	const full = join(ROOT, path);
	mkdirSync(join(full, ".."), { recursive: true });
	writeFileSync(full, text);
}

// The source hook the child resolves workspace packages with. Written as a file so `--import` can
// load it before the CLI's own imports are resolved.
write(
	"hooks.mjs",
	`import { existsSync } from "node:fs";
import { registerHooks } from "node:module";

import { registerBrandedAppConstants } from "./brand-harness.mjs";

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

registerHooks({
	resolve(specifier, context, nextResolve) {
		const found = resolveSource(specifier);
		if (found) return { url: \`file://\${found}\`, shortCircuit: true };
		return nextResolve(specifier, context);
	},
});

// The recording names the product: render the original with dpi's app constants, so the help page's
// column padding comes out right instead of being substituted afterwards.
registerBrandedAppConstants();
`,
);
// The child runs `hooks.mjs` from this scratch directory, so the shared helper and the rule set it
// imports are copied beside it.
write("brand.mjs", readFileSync(new URL("../brand.mjs", import.meta.url), "utf8"));
write(
	"brand-harness.mjs",
	readFileSync(new URL("./brand-harness.mjs", import.meta.url), "utf8").replace(
		'from "../brand.mjs"',
		'from "./brand.mjs"',
	),
);

// Two providers with an inline key, so the model table and `auth print-*` have something to list.
// The ids are chosen for the ordering rules: case (`Zeta-2` against `zeta-1`), punctuation (`b-1`
// against `b_1`) and a non-ASCII name whose UTF-16 length differs from its byte length.
write(
	"agent/models.json",
	`{
  "providers": {
    "zzz": {
      "api": "openai-completions",
      "baseUrl": "http://127.0.0.1:18080/v1",
      "apiKey": "zzz-key",
      "models": [
        { "id": "Zeta-2", "contextWindow": 128000, "maxTokens": 8192 },
        { "id": "zeta-1", "contextWindow": 1000000, "maxTokens": 32000, "reasoning": true },
        { "id": "gpt-4.1", "contextWindow": 128000, "maxTokens": 16384 },
        { "id": "gpt-4o", "contextWindow": 128000, "maxTokens": 16384 }
      ]
    },
    "aaa": {
      "api": "openai-completions",
      "baseUrl": "http://127.0.0.1:18080/v1",
      "apiKey": "aaa-key",
      "models": [
        { "id": "b_1", "contextWindow": 200000, "maxTokens": 64000 },
        { "id": "b-1", "contextWindow": 72000, "maxTokens": 1234 },
        { "id": "Ünicode", "contextWindow": 512.5, "maxTokens": 100 },
        { "id": "A-model", "contextWindow": 2500000, "maxTokens": 128000, "input": ["text", "image"] }
      ]
    }
  }
}
`,
);

// Three extension flags: a described boolean, a described string, and one with neither.
write(
	"ext/flags.js",
	`export default function (api) {
	api.registerFlag("demo", { type: "boolean", description: "A demo boolean flag" });
	api.registerFlag("demo-value", { type: "string", description: "A demo string flag" });
	api.registerFlag("nodefault", { type: "boolean" });
}
`,
);

// A fixed session: two message entries and the two change entries a real run writes. It is written
// here rather than recorded from a run so the export's input is stable. The header's `cwd` is a fixed
// literal rather than the temporary root: the export base64-encodes the session document, so a path
// that differs between the recording and the test would differ inside the payload too.
const SESSION = [
	{
		type: "session",
		version: 3,
		id: "01a223c8-0000-7000-8000-000000000000",
		timestamp: "2026-01-01T00:00:00.000Z",
		cwd: "/session-golden/project",
	},
	{
		type: "model_change",
		id: "00000001",
		parentId: null,
		timestamp: "2026-01-01T00:00:00.001Z",
		provider: "mock",
		modelId: "model-1",
	},
	{
		type: "thinking_level_change",
		id: "00000002",
		parentId: "00000001",
		timestamp: "2026-01-01T00:00:00.002Z",
		thinkingLevel: "off",
	},
	{
		type: "message",
		id: "00000003",
		parentId: "00000002",
		timestamp: "2026-01-01T00:00:01.000Z",
		message: { role: "user", content: [{ type: "text", text: "hello there" }], timestamp: 0 },
	},
	{
		type: "message",
		id: "00000004",
		parentId: "00000003",
		timestamp: "2026-01-01T00:00:02.000Z",
		message: {
			role: "assistant",
			content: [{ type: "text", text: "Hello from the mock provider." }],
			api: "openai-completions",
			provider: "mock",
			model: "model-1",
			usage: {
				input: 12,
				output: 5,
				cacheRead: 0,
				cacheWrite: 0,
				totalTokens: 17,
				cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
			},
			stopReason: "stop",
			timestamp: 1000,
		},
	},
]
	.map((entry) => JSON.stringify(entry))
	.join("\n")
	.concat("\n");
write("project/session.jsonl", SESSION);

/** Replaces the temporary root with `<root>` so a fixture outlives this run. */
function strip(text) {
	return text
		.replaceAll(`${REPOSITORY_ROOT}/packages/coding-agent`, "<package>")
		.replaceAll(ROOT, "<root>");
}

const BASE_ENV = {
	PATH: process.env.PATH,
	HOME,
	// Both spellings: the recording renders with dpi's app constants, so the original reads the
	// `DPI_` variable, while the harness writes the agent directory for either.
	PI_OFFLINE: "1",
	DPI_OFFLINE: "1",
};

/** Runs the CLI once and records what it wrote. */
function run(argv, agent) {
	const child = (() => {
		try {
			const stdout = execFileSync(
				process.execPath,
				[
					"--experimental-strip-types",
					"--no-warnings",
					"--import",
					join(ROOT, "hooks.mjs"),
					CLI,
					...argv,
				],
				{
					cwd: PROJECT,
					env: { ...BASE_ENV, PI_CODING_AGENT_DIR: agent, DPI_CODING_AGENT_DIR: agent },
					encoding: "utf8",
					stdio: ["ignore", "pipe", "pipe"],
				},
			);
			return { stdout, stderr: "", exitCode: 0 };
		} catch (error) {
			return {
				stdout: typeof error.stdout === "string" ? error.stdout : "",
				stderr: typeof error.stderr === "string" ? error.stderr : "",
				exitCode: error.status ?? 1,
			};
		}
	})();
	return child;
}

const SCENARIOS = [
	{ name: "version", argv: ["--version"], agent: "models" },
	{ name: "help", argv: ["--help"], agent: "models" },
	{ name: "help_extension_flags", argv: ["-e", join(ROOT, "ext/flags.js"), "--help"], agent: "models" },
	{ name: "list_models", argv: ["--list-models"], agent: "models" },
	{ name: "list_models_search", argv: ["--list-models", "zeta"], agent: "models" },
	{ name: "list_models_no_match", argv: ["--list-models", "nope"], agent: "models" },
	{ name: "list_models_empty", argv: ["--list-models"], agent: "empty" },
	{ name: "config_help", argv: ["config", "--help"], agent: "models" },
	{ name: "install_help", argv: ["install", "--help"], agent: "models" },
	{ name: "remove_help", argv: ["remove", "--help"], agent: "models" },
	{ name: "uninstall_help", argv: ["uninstall", "--help"], agent: "models" },
	{ name: "update_help", argv: ["update", "--help"], agent: "models" },
	{ name: "list_help", argv: ["list", "--help"], agent: "models" },
	{ name: "install_no_source", argv: ["install"], agent: "models" },
	{ name: "install_unknown_option", argv: ["install", "npm:@foo/bar", "--bogus"], agent: "models" },
	{ name: "remove_no_source", argv: ["remove"], agent: "models" },
	{ name: "list_empty", argv: ["list"], agent: "empty" },
	{ name: "auth_print_unknown_provider", argv: ["auth", "print-api-key", "--provider", "nope"], agent: "models" },
	{ name: "auth_print_api_key", argv: ["auth", "print-api-key", "--provider", "zzz"], agent: "models" },
	{ name: "auth_print_api_key_with_model", argv: ["auth", "print-api-key", "--provider", "aaa", "--model", "b-1"], agent: "models" },
	{ name: "auth_print_bearer_token_of_api_key", argv: ["auth", "print-bearer-token", "--provider", "zzz"], agent: "models" },
	{ name: "auth_print_ambiguous", argv: ["auth", "print-api-key"], agent: "models" },
	{ name: "auth_check_ready", argv: ["auth", "check", "--provider", "zzz"], agent: "models" },
	{ name: "auth_check_unknown", argv: ["auth", "check", "--provider", "nope"], agent: "models" },
	{ name: "print_unknown_provider", argv: ["--provider", "nope", "-p", "hi"], agent: "models" },
	{ name: "export_missing_file", argv: ["--export", "missing.jsonl"], agent: "models" },
];

const scenarios = [];
for (const scenario of SCENARIOS) {
	const agent = scenario.agent === "models" ? AGENT : EMPTY_AGENT;
	const result = run(scenario.argv, agent);
	scenarios.push({
		name: scenario.name,
		argv: scenario.argv.map((argument) => strip(argument)),
		agent: scenario.agent,
		stdout: strip(result.stdout),
		stderr: strip(result.stderr),
		exitCode: result.exitCode,
	});
}

// The export scenario writes a file; run it in a clean directory so the default name is visible and
// nothing from an earlier scenario is overwritten. The session is written there immediately before
// the run, so the export reads the bytes the recording describes.
const EXPORT_DIR = join(ROOT, "export");
mkdirSync(EXPORT_DIR, { recursive: true });
const exportRun = (() => {
	rmSync(join(EXPORT_DIR, "session.jsonl"), { force: true });
	writeFileSync(join(EXPORT_DIR, "session.jsonl"), SESSION);
	try {
		const stdout = execFileSync(
			process.execPath,
			[
				"--experimental-strip-types",
				"--no-warnings",
				"--import",
				join(ROOT, "hooks.mjs"),
				CLI,
				"--export",
				"session.jsonl",
			],
			{
				cwd: EXPORT_DIR,
				env: { ...BASE_ENV, PI_CODING_AGENT_DIR: AGENT, DPI_CODING_AGENT_DIR: AGENT },
				encoding: "utf8",
				stdio: ["ignore", "pipe", "pipe"],
			},
		);
		return { stdout, stderr: "", exitCode: 0 };
	} catch (error) {
		return {
			stdout: typeof error.stdout === "string" ? error.stdout : "",
			stderr: typeof error.stderr === "string" ? error.stderr : "",
			exitCode: error.status ?? 1,
		};
	}
})();

// The export names its file after the session, and the session after the app: `dpi-session-session`.
const exportedName = "dpi-session-session.html";
const exportedPath = join(EXPORT_DIR, exportedName);
const exportedHtml = existsSync(exportedPath) ? readFileSync(exportedPath, "utf8") : undefined;

// The explicit output path, which is the same document written where the second argument names.
const exportExplicitRun = (() => {
	try {
		const stdout = execFileSync(
			process.execPath,
			[
				"--experimental-strip-types",
				"--no-warnings",
				"--import",
				join(ROOT, "hooks.mjs"),
				CLI,
				"--export",
				"session.jsonl",
				"custom.html",
			],
			{
				cwd: EXPORT_DIR,
				env: { ...BASE_ENV, PI_CODING_AGENT_DIR: AGENT, DPI_CODING_AGENT_DIR: AGENT },
				encoding: "utf8",
				stdio: ["ignore", "pipe", "pipe"],
			},
		);
		return { stdout, stderr: "", exitCode: 0 };
	} catch (error) {
		return {
			stdout: typeof error.stdout === "string" ? error.stdout : "",
			stderr: typeof error.stderr === "string" ? error.stderr : "",
			exitCode: error.status ?? 1,
		};
	}
})();
const explicitPath = join(EXPORT_DIR, "custom.html");
const explicitHtml = existsSync(explicitPath) ? readFileSync(explicitPath, "utf8") : undefined;

/** The `--token: value;` declarations the CSS carries, in the original's order. */
function themeVarNames(html) {
	const block = html.split(":root {")[1]?.split("}")[0] ?? "";
	return [...block.matchAll(/--([A-Za-z0-9]+):/g)].map((match) => match[1]);
}

const fixture = {
	scenarios,
	export: {
		argv: ["--export", "session.jsonl"],
		stdout: strip(exportRun.stdout),
		stderr: strip(exportRun.stderr),
		exitCode: exportRun.exitCode,
		session: strip(SESSION),
		outputName: exportedName,
		html: exportedHtml === undefined ? undefined : strip(exportedHtml),
		themeVarNames: exportedHtml === undefined ? undefined : themeVarNames(exportedHtml),
		explicit: {
			argv: ["--export", "session.jsonl", "custom.html"],
			stdout: strip(exportExplicitRun.stdout),
			stderr: strip(exportExplicitRun.stderr),
			exitCode: exportExplicitRun.exitCode,
			outputName: "custom.html",
			// The two runs are the same document; recording it twice would only double the fixture.
			sameAsDefault: explicitHtml !== undefined && explicitHtml === exportedHtml,
		},
	},
};

// The rendered text is branded word by word; the exported document is left byte for byte as the
// original wrote it, because it embeds vendored sources (highlight.js grammars contain `pi` as a
// language's function name) and base64 session data that a text substitution would corrupt.
for (const scenario of fixture.scenarios) {
	scenario.stdout = brandText(scenario.stdout, ["words"]);
	scenario.stderr = brandText(scenario.stderr, ["words"]);
}
fixture.export.stdout = brandText(fixture.export.stdout, ["words"]);
fixture.export.stderr = brandText(fixture.export.stderr, ["words"]);
fixture.export.explicit.stdout = brandText(fixture.export.explicit.stdout, ["words"]);
fixture.export.explicit.stderr = brandText(fixture.export.explicit.stderr, ["words"]);
process.stdout.write(`${JSON.stringify(fixture)}\n`);
rmSync(ROOT, { recursive: true, force: true });
