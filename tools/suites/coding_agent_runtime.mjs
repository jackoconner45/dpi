// Golden values for the coding agent's runtime entry shims.
//
// Four modules' observable answers are recorded here, each by importing the real TypeScript:
//
//   1. `core/client-identity.ts` — `getClientIdentity()`: the identity pi sends to providers.
//   2. `core/extensions/pi-ai-extension-view.ts` — `StringEnum`: the schema it builds, for every
//      combination of the optional `description` and `default` (including the empty string, which
//      the original's `&&` spreads drop).
//   3. `experimental/source-resolver.ts` — the tsconfig path aliases it registers, and what
//      `import.meta.resolve` answers for a corpus of specifiers once they are registered. A
//      resolution is recorded relative to the repository root so the fixture is machine-independent;
//      a refused specifier records the message the resolver throws.
//   4. `bun/restore-sandbox-env.ts` — `/proc/self/environ` as the module reads it, and the
//      environment it recovers from it. The child process starts with a fixed environment, so the
//      recorded text is a controlled input rather than this machine's.
//
// Usage: node tools/gen-golden.mjs coding_agent_runtime \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_runtime.json

import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { tmpdir } from "node:os";
import { join, relative } from "node:path";

const REPOSITORY_ROOT = "/home/malachi/pi";
const CODING_AGENT = `${REPOSITORY_ROOT}/packages/coding-agent/src`;

// A source checkout has no `dist/`, so the workspace packages resolve to their source entry points.
// The provider catalogues `pi-ai` imports are gitignored, so a JSON import under `data/` is served
// an empty document; only `client-identity.ts` reaches them, and it reads no member of one.
registerHooks({
	resolve(specifier, context, nextResolve) {
		const sources = {
			"@earendil-works/pi-ai": `${REPOSITORY_ROOT}/packages/ai/src/index.ts`,
			"@earendil-works/pi-ai/compat": `${REPOSITORY_ROOT}/packages/ai/src/compat.ts`,
			"@earendil-works/pi-schema": `${REPOSITORY_ROOT}/packages/schema/src/index.ts`,
			"@earendil-works/pi-schema/formats": `${REPOSITORY_ROOT}/packages/schema/src/formats/index.ts`,
			"@earendil-works/pi-telemetry": `${REPOSITORY_ROOT}/packages/telemetry/src/index.ts`,
		};
		if (sources[specifier]) return { url: `file://${sources[specifier]}`, shortCircuit: true };
		if (specifier.endsWith(".json") && specifier.includes("/data/")) {
			return { url: `file://${emptyJsonPath()}`, shortCircuit: true };
		}
		return nextResolve(specifier, context);
	},
});

/** An empty JSON document, created once, for the provider data modules a checkout omits. */
let emptyJson;
function emptyJsonPath() {
	if (!emptyJson) {
		const dir = mkdtempSync(join(tmpdir(), "pi-empty-json-"));
		emptyJson = join(dir, "empty.json");
		writeFileSync(emptyJson, "{}");
	}
	return emptyJson;
}

/** A resolved `file:` URL as a repository-relative path, like the fixture stores it. */
function relativeUrl(url) {
	if (!url.startsWith("file://")) return url;
	const path = new URL(url).pathname;
	return relative(REPOSITORY_ROOT, path);
}

/** The fixpoint specifiers, and what the resolver must answer for each. */
const RESOLVER_SPECIFIERS = [
	"@earendil-works/pi-ai",
	"@earendil-works/pi-ai/utils/sse",
	"@earendil-works/pi-ai/dist/utils/sse",
	"@earendil-works/pi-ai/providers/model-schema",
	"@earendil-works/pi-coding-agent",
	"@earendil-works/pi-coding-agent/core/event-bus",
	"@earendil-works/pi-coding-agent/hooks",
	"@earendil-works/pi-durable/testing",
	"@earendil-works/pi-tui",
	"@earendil-works/pi-ai/nope-module",
	"@earendil-works/pi-coding-agent/nope/module",
	"typebox",
	"node:fs",
];

/** The environment the sandbox-env child starts with: duplicates, `=` in a value, an empty one. */
const SANDBOX_ENV = {
	ALPHA: "1",
	EMPTY: "",
	FOO: "a=b",
	SPACED: "a b",
	ZZ_LAST: "z",
};

const SANDBOX_CHILD = `
process.argv[2] === "bun" ? (process.versions.bun = "1.3.0") : undefined;
for (const key of Object.keys(process.env)) delete process.env[key];
if (process.argv[2] === "already-set") process.env.KEPT = "yes";
const { restoreSandboxEnv } = await import(${JSON.stringify(`${CODING_AGENT}/bun/restore-sandbox-env.ts`)});
restoreSandboxEnv();
const pairs = Object.entries(process.env).sort(([left], [right]) => (left < right ? -1 : left > right ? 1 : 0));
console.log(JSON.stringify({ pairs }));
`;

/** Runs the sandbox-env module in a child with a fixed environment, one mode per case. */
function sandboxCase(mode) {
	const script = join(mkdtempSync(join(tmpdir(), "pi-sandbox-env-")), "child.mjs");
	writeFileSync(script, SANDBOX_CHILD);
	const result = spawnSync(process.execPath, [script, mode], {
		encoding: "utf8",
		env: SANDBOX_ENV,
	});
	if (result.status !== 0) throw new Error(`sandbox child failed: ${result.stderr}`);
	return JSON.parse(result.stdout).pairs;
}

/** `/proc/self/environ` as a child with `SANDBOX_ENV` holds it, or `null` where there is none. */
function procEnviron() {
	const script = join(mkdtempSync(join(tmpdir(), "pi-environ-")), "child.mjs");
	writeFileSync(
		script,
		`const { readFileSync } = await import("node:fs");
console.log(JSON.stringify(readFileSync("/proc/self/environ", "utf8")));
`,
	);
	const result = spawnSync(process.execPath, [script], { encoding: "utf8", env: SANDBOX_ENV });
	if (result.status !== 0) return null;
	return JSON.parse(result.stdout);
}

/** The tsconfig `paths` the resolver registers aliases from. */
function tsconfigPaths() {
	const tsconfig = JSON.parse(readFileSync(join(REPOSITORY_ROOT, "tsconfig.json"), "utf8"));
	return tsconfig.compilerOptions.paths;
}

export async function generate() {
	const { getClientIdentity } = await import(`${CODING_AGENT}/core/client-identity.ts`);
	const { StringEnum } = await import(`${CODING_AGENT}/core/extensions/pi-ai-extension-view.ts`);
	// Registering the resolver is what makes `import.meta.resolve` answer for the aliases below.
	await import(`${CODING_AGENT}/experimental/source-resolver.ts`);

	const resolverCases = RESOLVER_SPECIFIERS.map((specifier) => {
		try {
			return { specifier, resolved: relativeUrl(import.meta.resolve(specifier)), error: null };
		} catch (error) {
			return { specifier, resolved: null, error: error.message };
		}
	});

	const stringEnumCases = [
		{ values: ["a", "b"], options: null },
		{ values: ["x", "y"], options: { description: "pick", default: "y" } },
		{ values: ["x"], options: { description: "" } },
		{ values: [], options: null },
		{ values: ["x"], options: { default: "x" } },
	];

	return {
		clientIdentity: { version: clientVersion(), identity: getClientIdentity() },
		stringEnum: stringEnumCases.map(({ values, options }) => ({
			values,
			options,
			schema: options === null ? StringEnum(values) : StringEnum(values, options),
		})),
		sourceResolver: { paths: tsconfigPaths(), cases: resolverCases },
		sandboxEnv: {
			environ: procEnviron(),
			cases: [
				{ name: "bun-empty", mode: "bun", pairs: sandboxCase("bun") },
				{ name: "not-bun", mode: "plain", pairs: sandboxCase("plain") },
				{ name: "bun-already-set", mode: "already-set", pairs: sandboxCase("already-set") },
			],
		},
	};
}

/** The version `client-identity.ts` reads from its own `package.json`. */
function clientVersion() {
	const pkg = JSON.parse(
		readFileSync(`${REPOSITORY_ROOT}/packages/coding-agent/package.json`, "utf8"),
	);
	return pkg.version || "0.0.0";
}
