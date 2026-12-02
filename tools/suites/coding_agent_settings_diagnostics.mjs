// Golden values for the settings diagnostics (core/settings-diagnostics.ts).
//
// Why these two functions need an oracle when they look trivial: both are only ever called where a user
// sees the result. The message text names the file a user has to edit, and the de-duplication decides
// whether one bad `settings.json` reads as one problem or two. A port that got either wrong would look
// correct in isolation.
//
// Usage: node tools/gen-golden.mjs coding_agent_settings_diagnostics \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_settings_diagnostics.json

import { existsSync, mkdtempSync, writeFileSync } from "node:fs";
import { registerHooks } from "node:module";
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

export async function generate() {
	const { collectSettingsDiagnostics, deduplicateDiagnostics } = await import(
		`${REPOSITORY_ROOT}/packages/coding-agent/src/core/settings-diagnostics.ts`
	);

	/** A settings manager standing in for the real one: only `drainErrors` is read. */
	const manager = (errors) => {
		let remaining = [...errors];
		return {
			drainErrors() {
				const drained = remaining;
				remaining = [];
				return drained;
			},
		};
	};

	/** One `collectSettingsDiagnostics` case. */
	const collectCase = (name, errors) => {
		const stub = manager(errors);
		const first = collectSettingsDiagnostics(stub);
		// A second call reports nothing, which is what makes the drain observable.
		const second = collectSettingsDiagnostics(stub);
		return {
			name,
			errors,
			diagnostics: first.map((diagnostic) => ({
				level: diagnostic.type,
				message: diagnostic.message,
			})),
			secondCall: second.map((diagnostic) => ({
				level: diagnostic.type,
				message: diagnostic.message,
			})),
		};
	};

	const collect = [
		// No errors: no diagnostics.
		collectCase("none", []),
		// An error with a path names the file, which is the message a user can act on.
		collectCase("with-path", [
			{ scope: "global", path: "/home/user/.pi/settings.json", error: { message: "Unexpected token }" } },
		]),
		// An error without a path falls back to naming the scope.
		collectCase("without-path", [
			{ scope: "project", path: undefined, error: { message: "Unexpected end of JSON input" } },
		]),
		// Both scopes at once: two diagnostics, in the order the errors were recorded.
		collectCase("both-scopes", [
			{ scope: "global", path: "/g/settings.json", error: { message: "bad global" } },
			{ scope: "project", path: undefined, error: { message: "bad project" } },
		]),
		// A path that is an empty string is falsy in the original's `path ? ... : ...`, so it takes the
		// scope branch. This is the case a port that matched `Some(path)` instead of the truthiness
		// would get wrong.
		collectCase("empty-path", [
			{ scope: "global", path: "", error: { message: "empty path" } },
		]),
		// An error with no path at all and no message: the message is whatever `error.message` is.
		collectCase("message-only", [
			{ scope: "project", path: null, error: { message: "" } },
		]),
	];

	/** One `deduplicateDiagnostics` case. */
	const dedupCase = (name, input) => ({
		name,
		input: input.map(({ type, message }) => ({ level: type, message })),
		output: deduplicateDiagnostics(input).map((diagnostic) => ({
			level: diagnostic.type,
			message: diagnostic.message,
		})),
	});

	const deduplicate = [
		dedupCase("empty", []),
		// A single diagnostic is kept.
		dedupCase("single", [{ type: "warning", message: "a" }]),
		// Two identical warnings collapse to the first: this is the reported case, where startup and the
		// running session both report one malformed file.
		dedupCase("identical", [
			{ type: "warning", message: "Invalid settings file /x: bad" },
			{ type: "warning", message: "Invalid settings file /x: bad" },
		]),
		// The same message at a different level is a different diagnostic, which is why the original's
		// key is `type\0message` and not the message alone.
		dedupCase("same-message-different-level", [
			{ type: "warning", message: "same" },
			{ type: "error", message: "same" },
		]),
		// The first occurrence decides the order, and a later duplicate does not move it.
		dedupCase("order-preserved", [
			{ type: "warning", message: "first" },
			{ type: "warning", message: "second" },
			{ type: "warning", message: "first" },
			{ type: "error", message: "third" },
			{ type: "warning", message: "second" },
		]),
		// The original's key joins with a NUL, so a message containing a NUL byte cannot collide with a
		// different (type, message) pair by accident. Both are distinct here.
		dedupCase("nul-in-message", [
			{ type: "warning", message: "a\u0000b" },
			{ type: "warning", message: "a" },
			{ type: "warning", message: "b" },
		]),
	];

	return {
		generatedBy: "tools/suites/coding_agent_settings_diagnostics.mjs",
		sources: ["packages/coding-agent/src/core/settings-diagnostics.ts"],
		collect,
		deduplicate,
	};
}
