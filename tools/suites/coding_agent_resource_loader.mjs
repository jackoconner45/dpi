// Golden values for the coding agent's resource loader (`core/resource-loader.ts`).
//
// `DefaultResourceLoader.reload()` is the one place where settings, packages, auto-discovered
// directories and built-in extensions meet, and every ordering decision it makes is observable only
// through what it hands back: the extension set, the skill/prompt/theme lists, and one diagnostic
// list per resource type. This suite drives the real class over a temporary agent dir and project
// dir and records those answers.
//
// What makes each case load-bearing:
//
//   1. **Discovery order and scope.** `resolve()` walks the package's own entries first, then
//      auto-discovered directories, then built-ins, and a resource's `sourceInfo` says which of those
//      claimed it (`auto`/user, `auto`/project, the settings source string + `origin: "package"`,
//      `builtin`). The recorded `sourceInfo` objects are the only window onto that decision.
//   2. **Collisions.** A skill, a prompt and a theme each collide by name across scopes, and the
//      loser is a `collision` diagnostic naming both paths - a silent overwrite would make the
//      reason a name resolves where it does unknowable.
//   3. **A theme path that is a directory, a theme file that is not JSON, and one that is malformed**
//      produce three different diagnostics with the original's exact lowercase text, plus the theme
//      objects that did load (name, source path, resolved colours).
//   4. **Extension failures are per path.** A built-in that another extension replaces is dropped
//      with a warning naming the winner; two extensions registering the same tool name are both
//      kept and reported; a factory that throws is an error against its synthetic path; an
//      extension file with no factory is the loader's own sentence.
//   5. **Project trust is a two-pass decision.** The pre-trust pass loads inline factories with
//      project settings forced off, then the final pass reuses them - so with
//      `resolveProjectTrust: () => false` the project's packages, skills and `SYSTEM.md` never load,
//      while inline extensions appear exactly once.
//   6. **The API flags are subtractive, not additive.** `noSkills` still loads the paths a CLI
//      passed; `disabledBuiltinExtensions` removes a built-in by name where the settings can too.
//
// Everything path-shaped is recorded with the temporary root replaced by `<root>`, so the fixture
// does not name a directory that will not exist later. The Rust test writes the same tree (the file
// list is recorded under `trees` so the two sides cannot disagree about it), sets `HOME` to the same
// tree's `home/`, and applies the same substitution.
//
// The root is created under `/tmp` rather than `os.tmpdir()`: the loader discovers
// `<home>/.agents/skills` and every `.agents/skills` of the ancestors of the working directory, so a
// working directory under the real home would add the machine's own skills to every list. The
// fixture asserts that no recorded path escapes the root, which is what keeps that honest.
//
// Ordering: `readdirSync` returns entries in filesystem order, which is not a property of either
// implementation. Every recorded list is therefore sorted by a key the filesystem cannot influence
// (a path, a name), while lists whose order the loader itself decides - the context files, the
// extensions, the append-system-prompt sources - are recorded as they came.
//
// Not reachable without an installed package: the `installFailures` path (`resolve()` only produces
// it when an npm or git source cannot be installed, which needs the network) and the
// `packageCommandOutput`/`onPackageProgress` plumbing. What is left of the install warnings, the
// message `formatPackageInstallWarning` builds, is recorded for all three scopes.
//
// Usage: node tools/gen-golden.mjs coding_agent_resource_loader \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_resource_loader.json
//
// The suite is not registered in `tools/gen-golden.mjs` (another agent owns that file), so it is run
// directly: `node tools/suites/coding_agent_resource_loader.mjs > <fixture>` prints the same JSON.

import { existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";

import { THEME_TOKENS as THEME_TOKEN_DESCRIPTORS } from "file:///home/malachi/pi/packages/coding-agent/src/modes/interactive/theme/theme-tokens.ts";

const REPOSITORY_ROOT = "/home/malachi/pi";
const CODING_AGENT = `${REPOSITORY_ROOT}/packages/coding-agent/src`;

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
		const dir = mkdtempSync(join(baseDir(), "pi-empty-json-"));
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
		// `pi-ai`'s provider model data is generated and gitignored, so a source checkout cannot read
		// it; the extension loader's alias graph touches it, and nothing here reads the answer.
		if (specifier.endsWith(".json") && specifier.includes("/data/")) {
			return { url: `file://${emptyJsonPath()}`, shortCircuit: true };
		}
		return nextResolve(specifier, context);
	},
});

function baseDir() {
	return existsSync("/tmp") ? "/tmp" : tmpdir();
}

// ============================================================================
// The tree
// ============================================================================

const skill = (name, description, extra = "") =>
	`---\nname: ${name}\ndescription: ${description}\n${extra}---\n\n# ${name}\n`;

const prompt = (description, hint) =>
	`---\ndescription: ${description}\n${hint === undefined ? "" : `argument-hint: ${hint}\n`}---\n\nBody of the prompt.\n`;

const RED = "#ff0000";
const BLUE = "#0000ff";

/**
 * A theme document that states every token.
 *
 * A token left to its fallback is a diagnostic the loader reports (`Theme token X has unresolved
 * fallback Y`) and the theme does not load, so a case that wants a *loaded* theme has to state all
 * of them. `overrides` varies the few tokens a case is about.
 */
function themeDocument(name, overrides) {
	const colors = {};
	for (const token of Object.keys(THEME_TOKEN_DESCRIPTORS)) colors[token] = RED;
	return `${JSON.stringify({ name, colors: { ...colors, ...overrides } }, null, 2)}\n`;
}

/** Every file the scenarios need, with the temporary root left as `ROOT/`. */
const TREE = {
	// A home directory of this suite's own, so `<home>/.agents/skills` is a recorded case rather than
	// whatever the machine happens to have.
	"home/.agents/skills/home-agent-skill/SKILL.md": skill("home-agent-skill", "Discovered from the home .agents dir"),

	"agent/AGENTS.md": "# Global context\n\nGlobal agent instructions.\n",
	"agent/SYSTEM.md": "Global system prompt.\n",
	"agent/APPEND_SYSTEM.md": "Global append.\n",
	"agent/skills/global-alpha/SKILL.md": skill("alpha", "Global alpha"),
	"agent/skills/global-beta/SKILL.md": skill("beta", "Global beta"),
	"agent/prompts/global-review.md": prompt("Global review"),
	"agent/prompts/global-triage.md": prompt("Global triage", "<issue>"),
	"agent/themes/action.json": themeDocument("action", { text: RED, userMessageText: BLUE }),
	"agent/themes/broken.json": "{ not json at all\n",
	"agent/themes/notes.txt": "Not a .json file, so auto-discovery never sees it.\n",

	"project/.pi/settings.json": `${JSON.stringify({ packages: ["../../pkg"] }, null, 2)}\n`,
	"project/.pi/SYSTEM.md": "Project system prompt.\n",
	"project/.pi/APPEND_SYSTEM.md": "Project append.\n",
	"project/.pi/skills/alpha/SKILL.md": skill("alpha", "Project alpha"),
	"project/.pi/skills/project-only/SKILL.md": skill("project-only", "Project only"),
	"project/.pi/prompts/review.md": prompt("Project review"),
	"project/.pi/themes/action.json": themeDocument("action", { text: BLUE, userMessageText: BLUE }),
	"project/.pi/themes/project-only.json": themeDocument("project-only", { text: "" }),
	// A theme path that is a directory and a theme file that is not JSON: two of the loader's three
	// theme-path diagnostics. The third (a malformed file) comes from `agent/themes/broken.json`.
	"project/themes-not-json/readme.md": "A directory, not a theme file.\n",
	"project/AGENTS.override.md": "# Override\n\nThe override wins over AGENTS.md.\n",
	"project/AGENTS.md": "# Project context\n\nShadowed by the override.\n",

	// A local package: `resolve()` reads it, it contributes skills, prompts, themes and two
	// extension files (one loadable, one with no factory), and its package.json declares a
	// host-provided package in `dependencies`.
	"pkg/package.json": `${JSON.stringify(
		{
			name: "fixture-pkg",
			version: "1.0.0",
			dependencies: { "@earendil-works/pi-tui": "*", "@earendil-works/pi-ai": "*" },
			peerDependencies: { "@earendil-works/pi-tui": "*" },
		},
		null,
		2,
	)}\n`,
	"pkg/skills/pkg-skill/SKILL.md": skill("pkg-skill", "From the package"),
	"pkg/prompts/pkg-prompt.md": prompt("Package prompt"),
	"pkg/themes/pkg-theme.json": themeDocument("pkg-theme", {}),
	"pkg/extensions/good.js":
		"module.exports = function (pi) {\n" +
		"\tpi.registerFlag('pkg-flag', { type: 'boolean', default: false });\n" +
		"\tpi.registerCommand('pkg-command', { description: 'From the package', handler: async () => {} });\n" +
		"};\n",
	"pkg/extensions/no-factory.js": "// Nothing exported on purpose.\n",

	// Paths a CLI or an embedder passes in.
	"extra/extra-skill/SKILL.md": skill("extra-skill", "Passed on the command line"),
	"extra/extra-prompt.md": prompt("Extra prompt"),
	"extra/extra-theme.json": themeDocument("extra-theme", {}),
	"extra/not-a.json": "{\"name\": \"not-a-theme\"}",

	// The settings a second project uses: two subtractions, one by path and one by built-in name.
	"project-disabled/.pi/settings.json": `${JSON.stringify(
		{
			extensions: ["-builtin:demo"],
			skills: ["-skills/project-only"],
			prompts: ["-prompts/review.md"],
			themes: ["-themes/project-only.json"],
		},
		null,
		2,
	)}\n`,
	"project-disabled/.pi/skills/project-only/SKILL.md": skill("project-only", "Disabled by the settings"),
	"project-disabled/.pi/skills/kept/SKILL.md": skill("kept", "Not matched by the pattern"),
	"project-disabled/.pi/prompts/review.md": prompt("Disabled project review"),
	"project-disabled/.pi/prompts/kept.md": prompt("Kept project prompt"),
	"project-disabled/.pi/themes/project-only.json": themeDocument("project-only", {}),
	"project-disabled/.pi/themes/kept.json": themeDocument("kept-theme", {}),

	// A hand-written worktree layout: `.git` is a file naming the worktree's git dir, whose
	// `commondir` points at the main repository. No `git` binary is involved - the original reads
	// these files.
	"worktree/main/.git/HEAD": "ref: refs/heads/main\n",
	"worktree/main/.git/worktrees/feat/HEAD": "ref: refs/heads/feat\n",
	"worktree/main/.git/worktrees/feat/commondir": "../..\n",
	"worktree/main/AGENTS.md": "# Main repo context\n\nShadowed by the worktree's own copy.\n",
	"worktree/main/feature/.git": "gitdir: ROOT/worktree/main/.git/worktrees/feat\n",
	"worktree/main/feature/AGENTS.md": "# Worktree context\n\nThe worktree's own copy.\n",
	"worktree/main/feature/.pi/settings.json": "{}\n",
	"worktree/main/feature/src/AGENTS.md": "# Nested context\n\nDeeper than the worktree root.\n",

	// A plain nested project for the ancestor walk: `ctx/repo/sub` with context files at every
	// level, including a `CLAUDE.md` that loses to an `AGENTS.md` in the same directory.
	"ctx/agent/AGENTS.md": "# Agent context\n",
	"ctx/repo/AGENTS.md": "# Repo context\n",
	"ctx/repo/AGENTS.override.md": "# Repo override\n",
	"ctx/repo/CLAUDE.md": "# Repo Claude context\n\nLoses to AGENTS.override.md.\n",
	"ctx/repo/sub/AGENTS.md": "# Sub context\n",
	"ctx/repo/sub/.pi/settings.json": "{}\n",
};

// ============================================================================
// Projections
// ============================================================================

function substitute(value, root) {
	if (typeof value === "string") return value.split(root).join("ROOT");
	if (Array.isArray(value)) return value.map((entry) => substitute(entry, root));
	if (value === null || typeof value !== "object") return value;
	const copy = {};
	for (const [key, inner] of Object.entries(value)) copy[key] = substitute(inner, root);
	return copy;
}

const byKey = (key) => (left, right) => {
	const a = key(left);
	const b = key(right);
	if (a < b) return -1;
	if (a > b) return 1;
	return 0;
};

function expand(root, text) {
	return text.split("ROOT/").join(`${root}/`);
}

function writeTree(root, files) {
	for (const [path, text] of Object.entries(files)) {
		const full = join(root, expand(root, path));
		mkdirSync(dirname(full), { recursive: true });
		writeFileSync(full, expand(root, text));
	}
}

function diagnosticProjection(diagnostic) {
	return {
		type: diagnostic.type,
		message: diagnostic.message,
		path: diagnostic.path ?? null,
		collision: diagnostic.collision
			? {
					resourceType: diagnostic.collision.resourceType,
					name: diagnostic.collision.name,
					winnerPath: diagnostic.collision.winnerPath,
					loserPath: diagnostic.collision.loserPath,
				}
			: null,
	};
}

function sourceInfoProjection(sourceInfo) {
	if (!sourceInfo) return null;
	return {
		path: sourceInfo.path,
		source: sourceInfo.source,
		scope: sourceInfo.scope,
		origin: sourceInfo.origin,
		baseDir: sourceInfo.baseDir ?? null,
		changelogPath: sourceInfo.changelogPath ?? null,
	};
}

function extensionProjection(extension) {
	return {
		path: extension.path,
		resolvedPath: extension.resolvedPath,
		hidden: extension.hidden === true,
		replaceable: extension.replaceable === true,
		sourceInfo: sourceInfoProjection(extension.sourceInfo),
		tools: [...extension.tools.keys()].sort(),
		commands: [...extension.commands.entries()]
			.map(([name, command]) => ({
				name,
				description: command.description ?? null,
				sourceInfo: sourceInfoProjection(command.sourceInfo),
			}))
			.sort(byKey((entry) => entry.name)),
		flags: [...extension.flags.entries()]
			.map(([name, flag]) => ({
				name,
				type: flag.type,
				default: flag.default ?? null,
				extensionPath: flag.extensionPath,
			}))
			.sort(byKey((entry) => entry.name)),
		shortcuts: [...extension.shortcuts.keys()].sort(),
		handlerTags: [...extension.handlers.keys()].sort(),
	};
}

function extensionsProjection(result) {
	return {
		extensions: result.extensions.map(extensionProjection).sort(byKey((entry) => entry.path)),
		errors: result.errors.map((error) => ({ path: error.path, error: error.error })).sort(byKey((entry) => entry.path)),
		warnings: (result.warnings ?? [])
			.map((warning) => ({ path: warning.path, warning: warning.warning }))
			.sort(byKey((entry) => `${entry.path}\u0000${entry.warning}`)),
		flagValues: [...result.runtime.flagValues.entries()]
			.map(([name, value]) => ({ name, value }))
			.sort(byKey((entry) => entry.name)),
	};
}

function skillsProjection(result) {
	return {
		skills: result.skills
			.map((loaded) => ({
				name: loaded.name,
				description: loaded.description,
				filePath: loaded.filePath,
				baseDir: loaded.baseDir,
				disableModelInvocation: loaded.disableModelInvocation,
				sourceInfo: sourceInfoProjection(loaded.sourceInfo),
			}))
			.sort(byKey((entry) => `${entry.name}\u0000${entry.filePath}`)),
		diagnostics: result.diagnostics
			.map(diagnosticProjection)
			.sort(byKey((entry) => `${entry.type}\u0000${entry.message}\u0000${entry.path ?? ""}`)),
	};
}

function promptsProjection(result) {
	return {
		prompts: result.prompts
			.map((loaded) => ({
				name: loaded.name,
				description: loaded.description,
				argumentHint: loaded.argumentHint ?? null,
				content: loaded.content,
				filePath: loaded.filePath,
				sourceInfo: sourceInfoProjection(loaded.sourceInfo),
			}))
			.sort(byKey((entry) => `${entry.name}\u0000${entry.filePath}`)),
		diagnostics: result.diagnostics
			.map(diagnosticProjection)
			.sort(byKey((entry) => `${entry.type}\u0000${entry.message}\u0000${entry.path ?? ""}`)),
	};
}

function themesProjection(result, colorToHex) {
	return {
		themes: result.themes
			.map((loaded) => ({
				name: loaded.name ?? null,
				sourcePath: loaded.sourcePath ?? null,
				appearance: loaded.appearance,
				sourceInfo: sourceInfoProjection(loaded.sourceInfo),
				colors: Object.fromEntries(
					Object.entries(loaded.colors)
						.map(([token, color]) => [token, colorToHex(color)])
						.sort(byKey((entry) => entry[0])),
				),
			}))
			.sort(byKey((entry) => `${entry.name ?? ""}\u0000${entry.sourcePath ?? ""}`)),
		diagnostics: result.diagnostics
			.map(diagnosticProjection)
			.sort(byKey((entry) => `${entry.type}\u0000${entry.message}\u0000${entry.path ?? ""}`)),
	};
}

function agentsFilesProjection(result) {
	return {
		agentsFiles: result.agentsFiles.map((file) => ({ path: file.path, content: file.content })),
	};
}

function loaderProjection(loader, colorToHex) {
	const prompt = loader.getSystemPrompt();
	const promptSource = loader.getSystemPromptSource();
	return {
		extensions: extensionsProjection(loader.getExtensions()),
		skills: skillsProjection(loader.getSkills()),
		prompts: promptsProjection(loader.getPrompts()),
		themes: themesProjection(loader.getThemes(), colorToHex),
		agentsFiles: agentsFilesProjection(loader.getAgentsFiles()),
		systemPrompt: {
			content: prompt ?? null,
			source: promptSource ? { path: promptSource.path } : null,
		},
		appendSystemPrompt: {
			lines: loader.getAppendSystemPrompt(),
			sources: loader.getAppendSystemPromptSources().map((source) => ({ path: source.path })),
		},
	};
}

// ============================================================================
// Scenarios
// ============================================================================

const THROWING_FACTORY = async () => {
	throw new Error("fixture factory refused");
};

/** A named inline extension that registers one tool, so two of them collide. */
const toolFactory = (name) => async (pi) => {
	pi.registerTool({
		name,
		label: name,
		description: `The ${name} tool`,
		parameters: { type: "object", properties: {} },
		execute: async () => ({ content: [{ type: "text", text: "ok" }] }),
	});
};

async function loaderScenarios(root, modules) {
	const { DefaultResourceLoader, isBuiltinExtension, formatPackageInstallWarning } = modules;
	const { colorToHex } = await import(
		"file:///home/malachi/pi/packages/tui/src/colors.ts"
	);

	const builtinFactory = async (pi) => {
		pi.registerCommand("mcp", { description: "Built-in MCP", handler: async () => {} });
		pi.registerTool({
			name: "builtin-tool",
			label: "Built-in tool",
			description: "Registered by the built-in extension",
			parameters: { type: "object", properties: {} },
			execute: async () => ({ content: [{ type: "text", text: "ok" }] }),
		});
	};

	// `demo` is replaceable: an extension that claims its `/mcp` command drops it with a warning.
	// `second` is not, so an extension registering `second-flag` as well leaves both loaded.
	const secondBuiltin = async (pi) => {
		pi.registerFlag("second-flag", { type: "string", default: "on" });
	};

	const sharedFactories = () => [
		{ name: "demo", builtin: true, replaceable: true, hidden: true, factory: builtinFactory },
		{ name: "second", builtin: true, factory: secondBuiltin },
		{ name: "hidden-extension", hidden: true, factory: sameFactory("hidden-tool") },
		THROWING_FACTORY,
		toolFactory("shared"),
		toolFactory("shared"),
		{ name: "mcp-extension", factory: commandFactory("mcp", "A third-party MCP command") },
		{ name: "flag-extension", factory: flagFactory("second-flag") },
	];

	// The plain scenario: everything is on, the project is trusted by construction, and the paths a
	// CLI passed in are added on top of what discovery found.
	const plainLoader = new DefaultResourceLoader({
		cwd: join(root, "project"),
		agentDir: join(root, "agent"),
		extensionFactories: sharedFactories(),
		additionalSkillPaths: [join(root, "extra/extra-skill"), join(root, "missing/skill")],
		additionalPromptTemplatePaths: [join(root, "extra/extra-prompt.md"), join(root, "missing/prompt.md")],
		additionalThemePaths: [
			join(root, "extra/extra-theme.json"),
			join(root, "project/themes-not-json"),
			join(root, "extra/not-a.json"),
			join(root, "missing/theme.json"),
		],
		additionalExtensionPaths: [join(root, "missing/extension.js"), "builtin:ghost"],
	});
	await plainLoader.reload();
	const plain = loaderProjection(plainLoader, colorToHex);

	// `extendResources` after a reload: the merged path list is what the next update reads, so a path
	// added twice must still appear once, and the extension-provided source info wins over the
	// default a plain directory would get.
	plainLoader.extendResources({
		skillPaths: [
			{ path: join(root, "extra/extra-skill"), metadata: { source: "sdk", scope: "temporary", origin: "top-level" } },
			{ path: join(root, "extra/extra-skill"), metadata: { source: "sdk", scope: "temporary", origin: "top-level" } },
			{ path: join(root, "extra/extra-prompt.md"), metadata: { source: "sdk", scope: "temporary", origin: "top-level" } },
		],
		promptPaths: [
			{ path: join(root, "extra/extra-prompt.md"), metadata: { source: "sdk", scope: "temporary", origin: "top-level" } },
		],
		themePaths: [
			{
				path: join(root, "extra/extra-theme.json"),
				metadata: { source: "sdk", scope: "temporary", origin: "top-level", baseDir: "extra" },
			},
		],
	});
	const extended = {
		skills: skillsProjection(plainLoader.getSkills()),
		prompts: promptsProjection(plainLoader.getPrompts()),
		themes: themesProjection(plainLoader.getThemes(), colorToHex),
	};

	// A reload after a file changed: the closed extension cache is cleared and the prompt body is
	// re-read, which is what `/reload` promises.
	mkdirSync(join(root, "project/.pi/skills/added"), { recursive: true });
	writeFileSync(join(root, "project/.pi/prompts/review.md"), prompt("Project review, edited"));
	writeFileSync(join(root, "project/.pi/skills/added/SKILL.md"), skill("added", "Written after the first reload"));
	await plainLoader.reload();
	const reloaded = {
		skills: skillsProjection(plainLoader.getSkills()),
		prompts: promptsProjection(plainLoader.getPrompts()),
	};

	// The untrusted scenario: the same tree with the project untrusted, so the project's settings,
	// packages and `SYSTEM.md` never load and its auto-discovered resources are not collected. The
	// inline extensions are loaded by the pre-trust pass and then reused, not loaded twice.
	const untrustedLoader = new DefaultResourceLoader({
		cwd: join(root, "project"),
		agentDir: join(root, "agent"),
		extensionFactories: sharedFactories(),
	});
	await untrustedLoader.reload({ resolveProjectTrust: async () => false });
	const untrusted = loaderProjection(untrustedLoader, colorToHex);

	// The settings' own subtractions: a `-` entry per resource type in the project's settings, which
	// removes one auto-discovered path and one built-in by name while its siblings stay.
	const settingsDisabledLoader = new DefaultResourceLoader({
		cwd: join(root, "project-disabled"),
		agentDir: join(root, "agent"),
		extensionFactories: sharedFactories(),
		additionalSkillPaths: [join(root, "extra/extra-skill")],
		additionalPromptTemplatePaths: [join(root, "extra/extra-prompt.md")],
		additionalThemePaths: [join(root, "extra/extra-theme.json")],
	});
	await settingsDisabledLoader.reload();
	const settingsDisabled = loaderProjection(settingsDisabledLoader, colorToHex);

	// The API flags: `disabledBuiltinExtensions` removes the same built-in by name, and the `no*`
	// flags stop a resource type without stopping the paths a CLI passed.
	const flagLoader = new DefaultResourceLoader({
		cwd: join(root, "project-disabled"),
		agentDir: join(root, "agent"),
		extensionFactories: sharedFactories(),
		disabledBuiltinExtensions: ["second"],
		noSkills: true,
		noPromptTemplates: true,
		noThemes: true,
		noContextFiles: true,
		additionalSkillPaths: [join(root, "extra/extra-skill")],
		additionalPromptTemplatePaths: [join(root, "extra/extra-prompt.md")],
		additionalThemePaths: [join(root, "extra/extra-theme.json")],
	});
	await flagLoader.reload();
	const flags = loaderProjection(flagLoader, colorToHex);

	// `noExtensions` keeps the CLI's own `-e` paths and drops everything the settings contributed.
	const noExtensionsLoader = new DefaultResourceLoader({
		cwd: join(root, "project"),
		agentDir: join(root, "agent"),
		noExtensions: true,
		additionalExtensionPaths: [join(root, "pkg/extensions/good.js")],
	});
	await noExtensionsLoader.reload();
	const noExtensions = extensionsProjection(noExtensionsLoader.getExtensions());

	// Every override hook, each marking the answer it was handed so the fixture shows that the hook
	// runs at all and where its result lands.
	const overrideLoader = new DefaultResourceLoader({
		cwd: join(root, "project"),
		agentDir: join(root, "agent"),
		systemPrompt: "Explicit system prompt.\n",
		appendSystemPrompt: ["Explicit append.\n"],
		extensionsOverride: (base) => ({
			...base,
			warnings: [...(base.warnings ?? []), { path: "<overridden>", warning: "extensions override ran" }],
		}),
		skillsOverride: (base) => ({
			skills: base.skills,
			diagnostics: [
				...base.diagnostics,
				{ type: "warning", message: "skills override ran", path: "<overridden>" },
			],
		}),
		promptsOverride: (base) => ({
			prompts: base.prompts,
			diagnostics: [
				...base.diagnostics,
				{ type: "warning", message: "prompts override ran", path: "<overridden>" },
			],
		}),
		themesOverride: (base) => ({
			themes: base.themes,
			diagnostics: [
				...base.diagnostics,
				{ type: "warning", message: "themes override ran", path: "<overridden>" },
			],
		}),
		agentsFilesOverride: (base) => ({
			agentsFiles: [...base.agentsFiles, { path: "<overridden>", content: "agents files override ran\n" }],
		}),
		systemPromptOverride: (base) => `${base ?? ""}system prompt override ran\n`,
		appendSystemPromptOverride: (base) => [...base, "append system prompt override ran\n"],
	});
	await overrideLoader.reload();
	const overrides = loaderProjection(overrideLoader, colorToHex);

	// Context files: the global one first, then the ancestors from the shallowest to the deepest, with
	// an `AGENTS.override.md` winning its directory and a `CLAUDE.md` losing to it.
	const contextFiles = modules.loadProjectContextFiles({
		cwd: join(root, "ctx/repo/sub"),
		agentDir: join(root, "ctx/agent"),
	});

	// A linked worktree whose own `AGENTS.md` shadows the main repository's copy of the same file:
	// both occupy one logical repository scope, so only the worktree's is loaded. The nested
	// `src/AGENTS.md` still applies.
	const worktreeFiles = modules.loadProjectContextFiles({
		cwd: join(root, "worktree/main/feature/src"),
		agentDir: join(root, "ctx/agent"),
	});

	// The two install-warning texts that need no installation to build.
	const installWarnings = [
		formatPackageInstallWarning({ source: "npm:missing", scope: "user", message: "npm exited with code 1" }),
		formatPackageInstallWarning({ source: "npm:missing", scope: "project", message: "npm exited with code 1" }),
		formatPackageInstallWarning({ source: "git:example/missing", scope: "temporary", message: "git clone failed" }),
	];

	const builtinChecks = [
		isBuiltinExtension({ name: "a", builtin: true, factory: builtinFactory }),
		isBuiltinExtension({ name: "b", factory: builtinFactory }),
		isBuiltinExtension(sharedFactories()[2]),
	];

	return {
		plain,
		extended,
		reloaded,
		untrusted,
		settingsDisabled,
		flags,
		noExtensions,
		overrides,
		contextFiles: contextFiles.map((file) => ({ path: file.path, content: file.content })),
		worktreeFiles: worktreeFiles.map((file) => ({ path: file.path, content: file.content })),
		installWarnings,
		builtinChecks,
	};
}

/** A named extension that registers one command, which is how a built-in gets replaced. */
function commandFactory(name, description) {
	return async (pi) => {
		pi.registerCommand(name, { description, handler: async () => {} });
	};
}

/** A named extension that registers one flag. */
function flagFactory(name) {
	return async (pi) => {
		pi.registerFlag(name, { type: "boolean" });
	};
}

function sameFactory(toolName) {
	return async (pi) => {
		pi.registerTool({
			name: toolName,
			label: toolName,
			description: `The ${toolName} tool`,
			parameters: { type: "object", properties: {} },
			execute: async () => ({ content: [{ type: "text", text: "ok" }] }),
		});
	};
}

export async function generate() {
	const root = realpathSync(mkdtempSync(join(baseDir(), "pi-resource-loader-")));
	const previousHome = process.env.HOME;
	const previousUserProfile = process.env.USERPROFILE;
	const previousCwd = process.cwd();
	try {
		writeTree(root, TREE);
		process.env.HOME = join(root, "home");
		process.env.USERPROFILE = join(root, "home");
		// The working directory is an input of the loader itself: `resolvePath` calls in the code base
		// read `process.cwd()` for a relative `cwd`-relative base, so pin it inside the tree.
		process.chdir(join(root, "project"));

		const resourceLoader = await import(`${CODING_AGENT}/core/resource-loader.ts`);
		const themeModule = await import(`${CODING_AGENT}/modes/interactive/theme/theme.ts`);
		// A stated terminal colour pair, so a token the theme leaves at `""` resolves to a recorded
		// value rather than to the detecting host's.
		themeModule.setTerminalColors({
			foreground: { r: 0xc0, g: 0xc0, b: 0xc0 },
			background: { r: 0x10, g: 0x10, b: 0x10 },
		});

		const scenarios = await loaderScenarios(root, resourceLoader);
		const fixture = substitute({ tree: TREE, ...scenarios }, root);

		// Nothing outside the tree may appear in the fixture, or it names a path that will not exist
		// on the next machine.
		const text = JSON.stringify(fixture);
		if (text.includes(root) || text.includes(previousHome ?? "\u0000")) {
			throw new Error(`the fixture holds a path outside the tree: ${root} / ${previousHome}`);
		}
		return fixture;
	} finally {
		process.chdir(previousCwd);
		if (previousHome === undefined) delete process.env.HOME;
		else process.env.HOME = previousHome;
		if (previousUserProfile === undefined) delete process.env.USERPROFILE;
		else process.env.USERPROFILE = previousUserProfile;
		rmSync(root, { recursive: true, force: true });
	}
}

if (import.meta.url === `file://${process.argv[1]}`) {
	const fixture = await generate();
	process.stdout.write(`${JSON.stringify(fixture, null, "\t")}\n`);
}
