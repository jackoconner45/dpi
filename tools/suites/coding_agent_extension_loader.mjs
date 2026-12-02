// Golden values for the extension loader (`core/extensions/loader.ts`).
//
// The original's middle is `jiti`, which compiles and imports a `.ts` file. That part has no Rust
// counterpart, so it is not what this suite records. What it records is everything a caller can observe
// around it, by building a real two-directory extension tree, running the real
// `discoverAndLoadExtensions`/`loadExtensionFromFactory`/`createExtensionRuntime` against it, and writing
// down the answers:
//
//   * the pre-bind runtime: every member of `createExtensionRuntime()`, and whether calling it answers,
//     returns, throws, or rejects, with the message;
//   * discovery: which files loaded, in which directory tier, with which `sourceInfo`, `hidden` and
//     `replaceable`, and what each one registered;
//   * manifest handling: a `package.json` whose `pi.extensions` names entry points wins over `index.ts`,
//     a declared entry that does not exist is dropped, and a declared list that filters to nothing falls
//     back to `index.ts`;
//   * configured paths: a directory with a manifest loads the manifest's entry and not its `index.ts`, a
//     directory with neither loads the files it holds, and a file loads itself;
//   * per-extension error isolation: the exact text of both failure shapes, and that a failing extension
//     does not stop the ones after it;
//   * naming: the synthetic path of an inline extension (`<inline:N>`, `<inline:name>`, `builtin:name`) and
//     its `sourceInfo`;
//   * the registration surface's refusals, verbatim;
//   * the flag-default precedence rule: of two extensions declaring the same flag, the first one's default
//     is the value.
//
// Read directory order is the filesystem's, so nothing here records it: the loaded set is recorded sorted
// and each entry carries its tier, which is the order the loader itself decides (project, then agent
// directory, then configured). `tests/coding_agent_extension_loader.rs` asserts the tier order from that and
// compares the sets.
//
// Usage (the suite is not registered in `tools/gen-golden.mjs`):
//   node --input-type=module -e "const {writeFileSync}=await import('node:fs'); \
//     const suite=await import('./tools/suites/coding_agent_extension_loader.mjs'); \
//     writeFileSync('crates/dpi-coding-agent/tests/fixtures/coding_agent_extension_loader.json', \
//       JSON.stringify(await suite.generate(), null, '\t'))"

import { existsSync, mkdirSync, mkdtempSync, writeFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";

const REPOSITORY_ROOT = "/home/malachi/pi";

// A source checkout has no `dist/`, so every workspace package resolves to its source entry point. The
// provider catalogues `pi-ai` imports live under `data/` and are gitignored, so those are served an empty
// document.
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

/**
 * An extension whose factory registers one command and one handler, so the record shows it loaded.
 *
 * Written as CommonJS deliberately: the port evaluates the file's text in QuickJS, which has no `export`
 * syntax, and `module.exports` is the shape both loaders accept - jiti transpiles it, the engine's shim
 * provides `module`. Keeping the two trees' sources identical is what makes the recorded result a
 * comparison of the loaders rather than of their inputs.
 */
function commandExtension(command) {
	return `module.exports = function (api) {
	api.on("session_start", () => {});
	api.registerCommand(${JSON.stringify(command)}, { description: ${JSON.stringify(`${command} command`)}, handler: async () => {} });
};
`;
}

/** An extension declaring one string flag, with a default. */
function flagExtension(flag, value) {
	return `module.exports = function (api) {
	api.registerFlag(${JSON.stringify(flag)}, { description: ${JSON.stringify(`${flag} flag`)}, type: "string", default: ${JSON.stringify(value)} });
};
`;
}

export async function generate() {
	const { createExtensionRuntime, discoverAndLoadExtensions, loadExtensionFromFactory, loadExtensions } =
		await import(`${REPOSITORY_ROOT}/packages/coding-agent/src/core/extensions/loader.ts`);

	const root = mkdtempSync(join(tmpdir(), "pi-ext-loader-"));
	const cwd = join(root, "work");
	const agentDir = join(root, "agent");
	const configuredDir = join(root, "configured");
	const write = (path, content) => {
		mkdirSync(join(path, ".."), { recursive: true });
		writeFileSync(path, content);
	};

	// --- the project directory, which loads first ------------------------------------------------
	write(join(cwd, ".pi", "extensions", "project.ts"), commandExtension("project"));
	write(join(cwd, ".pi", "extensions", "shared.ts"), flagExtension("shared", "project"));
	write(join(cwd, ".pi", "extensions", "notes.md"), "not an extension\n");
	write(join(cwd, ".pi", "extensions", "nested", "index.ts"), commandExtension("nested"));

	// --- the agent directory, which loads second ------------------------------------------------
	write(join(agentDir, "extensions", "shared.ts"), flagExtension("shared", "global"));
	write(join(agentDir, "extensions", "broken.ts"), `module.exports = function () { throw new Error("factory exploded"); };\n`);
	write(join(agentDir, "extensions", "nofactory.ts"), "module.exports = { value: 1 };\n");
	write(join(agentDir, "extensions", "throws-on-import.ts"), `throw new Error("module exploded");\n`);

	// A manifest, with one entry that exists and one that does not.
	write(
		join(agentDir, "extensions", "pkg", "package.json"),
		JSON.stringify({ name: "pkg", pi: { extensions: ["one.ts", "missing.ts"] } }),
	);
	write(join(agentDir, "extensions", "pkg", "one.ts"), commandExtension("one"));

	// A manifest whose every entry is missing, and an `index.ts` to fall back to.
	write(
		join(agentDir, "extensions", "pkg2", "package.json"),
		JSON.stringify({ name: "pkg2", pi: { extensions: ["missing.ts"] } }),
	);
	write(join(agentDir, "extensions", "pkg2", "index.ts"), commandExtension("pkg2-index"));

	// --- configured paths, which load last ------------------------------------------------------
	write(
		join(configuredDir, "with-manifest", "package.json"),
		JSON.stringify({ name: "with-manifest", pi: { extensions: ["entry.ts"] } }),
	);
	write(join(configuredDir, "with-manifest", "entry.ts"), commandExtension("configured-entry"));
	write(join(configuredDir, "with-manifest", "index.ts"), commandExtension("configured-index"));
	write(join(configuredDir, "loose", "a.ts"), commandExtension("loose-a"));
	write(join(configuredDir, "loose", "b.ts"), commandExtension("loose-b"));
	write(join(configuredDir, "plain.ts"), commandExtension("plain"));

	// Only real paths under the temp root are relativized; a synthetic path (`<inline:1>`, `builtin:mcp`) is
	// already stable and is recorded as written.
	const relative = (path) => {
		if (path === undefined) return undefined;
		return path.startsWith(root) ? path.slice(root.length) || "/" : path;
	};
	/** An error message with the temp root folded out, so the fixture is stable. */
	const stable = (text) => text.split(root).join("<temp>");
	const relativeInfo = (info) => ({
		path: relative(info.path),
		source: info.source,
		scope: info.scope,
		origin: info.origin,
		baseDir: relative(info.baseDir),
	});

	/** The directory tier a loaded path came from, which is the precedence the loader decides. */
	const tierOf = (path) => {
		if (path.startsWith(join(cwd, ".pi", "extensions"))) return "project";
		if (path.startsWith(join(agentDir, "extensions"))) return "global";
		return "configured";
	};

	/** What one loaded extension is, with every path made relative to the temp root. */
	const describe = (extension) => ({
		path: relative(extension.path),
		resolvedPath: relative(extension.resolvedPath),
		tier: tierOf(extension.path),
		sourceInfo: relativeInfo(extension.sourceInfo),
		hidden: extension.hidden ?? null,
		replaceable: extension.replaceable ?? null,
		handlers: [...extension.handlers.keys()],
		tools: [...extension.tools.keys()],
		commands: [...extension.commands.entries()].map(([name, command]) => ({
			name,
			description: command.description ?? null,
			extensionPath: relative(extension.path),
		})),
		flags: [...extension.flags.values()].map((flag) => ({
			name: flag.name,
			type: flag.type,
			default: flag.default ?? null,
			extensionPath: relative(flag.extensionPath),
		})),
		shortcuts: [...extension.shortcuts.keys()],
		messageRenderers: [...extension.messageRenderers.keys()],
		entryRenderers: [...(extension.entryRenderers?.keys() ?? [])],
	});

	const discovered = await discoverAndLoadExtensions(
		[join(configuredDir, "with-manifest"), join(configuredDir, "loose"), join(configuredDir, "plain.ts")],
		cwd,
		agentDir,
	);

	const described = discovered.extensions.map(describe);
	const discovery = {
		// Sorted, because the order within one directory is the filesystem's and would never compare.
		extensions: [...described].sort((left, right) => (left.path < right.path ? -1 : left.path > right.path ? 1 : 0)),
		// In load order, which is the precedence the loader decides: every project extension, then every
		// agent-directory one, then every configured one.
		tierOrder: described.map((entry) => entry.tier),
		errors: discovered.errors.map((error) => ({
			path: relative(error.path),
			error: stable(error.error),
		})),
		warnings: discovered.warnings ?? [],
		flagValues: [...discovered.runtime.flagValues.entries()],
	};

	// --- the pre-bind runtime -------------------------------------------------------------------
	//
	// Every member, probed once. A member that answers has to keep answering nothing rather than throwing,
	// and one that throws has to keep the original's message, because an extension author reads it.
	// One fresh runtime per member: a probe that mutated the shared one would record artefacts of its own
	// earlier calls (registering a virtual model with no definition makes `unregisterVirtualModel` throw,
	// for instance, which is not what that member does).
	const probedNames = Object.keys(createExtensionRuntime());
	const runtimeMembers = {};
	for (const key of probedNames) {
		const runtime = createExtensionRuntime();
		const value = runtime[key];
		if (typeof value !== "function") {
			runtimeMembers[key] = `value:${Array.isArray(value) ? "array" : typeof value}`;
			continue;
		}
		try {
			const answer = value();
			if (answer && typeof answer.then === "function") {
				try {
					await answer;
					runtimeMembers[key] = "resolved";
				} catch (error) {
					runtimeMembers[key] = `rejected: ${error.message}`;
				}
			} else {
				runtimeMembers[key] = "returned";
			}
		} catch (error) {
			runtimeMembers[key] = `threw: ${error.message}`;
		}
	}

	// --- inline extension naming ----------------------------------------------------------------
	//
	// The path is what a diagnostic quotes and what the startup list shows, so the three spellings are
	// recorded rather than described.
	const inlineContext = createExtensionRuntime();
	const eventBus = { on: () => () => {}, emit: () => {} };
	const inlineFactory = new Function(
		"api",
		`api.registerCommand("inline", { description: "inline command", handler: async () => {} });`,
	);
	const inline = [];
	for (const [index, path] of [
		[0, "<inline:1>"],
		[1, "<inline:first>"],
		[2, "builtin:mcp"],
	].entries()) {
		const extension = await loadExtensionFromFactory(inlineFactory, cwd, eventBus, inlineContext, path[1]);
		inline.push({
			path: extension.path,
			resolvedPath: relative(extension.resolvedPath),
			sourceInfo: relativeInfo(extension.sourceInfo),
			hidden: extension.hidden ?? null,
			replaceable: extension.replaceable ?? null,
			index: path[0],
			commands: [...extension.commands.keys()],
		});
	}

	// --- the registration surface's refusals ----------------------------------------------------
	//
	// Each is a factory that does one wrong thing; the loader turns the throw into the message recorded
	// here, which is what an extension author sees.
	const refusals = {};
	for (const [name, body] of Object.entries({
		emptyCommandName: `api.registerCommand("", { handler: async () => {} });`,
		commandWithoutHandler: `api.registerCommand("nameless", {});`,
		flagDefaultTypeMismatch: `api.registerFlag("bad", { type: "boolean", default: "string" });`,
		toolWithArrayParameters: `api.registerTool({ name: "arr", label: "arr", description: "d", parameters: [], execute: async () => ({ content: [] }) });`,
		providerByNameWithoutConfig: `api.registerProvider("proxy");`,
	})) {
		try {
			await loadExtensionFromFactory(new Function("api", body), cwd, eventBus, createExtensionRuntime(), `<inline:${name}>`);
			refusals[name] = null;
		} catch (error) {
			refusals[name] = stable(error.message);
		}
	}

	// --- what an API member answers before the runner binds -------------------------------------
	const unbound = createExtensionRuntime();
	const unboundExtension = await loadExtensionFromFactory(
		new Function("api", `api.registerFlag("mine", { type: "boolean", default: true });`),
		cwd,
		eventBus,
		unbound,
		"<inline:flags>",
	);
	const flagBeforeBind = {
		registered: unboundExtension.flags.size,
		runtimeValue: [...unbound.flagValues.entries()],
	};

	/** Reading an unregistered flag, which is `undefined` rather than a throw. */
	let unregisteredFlag;
	await loadExtensionFromFactory(
		new Function("api", `api.getFlag("not-mine");`),
		cwd,
		eventBus,
		createExtensionRuntime(),
		"<inline:flag-read>",
	).then(
		(extension) => {
			unregisteredFlag = { loaded: true, tools: extension.tools.size };
		},
		(error) => {
			unregisteredFlag = { loaded: false, error: error.message };
		},
	);

	// --- an empty load --------------------------------------------------------------------------
	const empty = await loadExtensions([], cwd, eventBus, createExtensionRuntime());

	return {
		root: "<temp>",
		discovery,
		runtimeMembers,
		inline,
		refusals,
		flagBeforeBind,
		unregisteredFlag,
		empty: {
			extensions: empty.extensions.length,
			errors: empty.errors.length,
			warnings: (empty.warnings ?? []).length,
		},
	};
}
