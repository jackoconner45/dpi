// Golden values for `core/package-manager.ts` and `package-manager-cli.ts`.
//
// The two modules decide four things that a plausible port gets subtly wrong, and every one of them is
// observable from this file's temporary tree:
//
//   1. **What a source is.** `parseSource` is private, so it is recorded through the four places its
//      answer reaches: `getInstalledPath` (an npm package, a repository and a local path all resolve to
//      a different directory), `listConfiguredPackages`, the `(filtered)` flag, and
//      `addSourceToSettings`'s normalisation of a local path into a settings-relative one.
//   2. **What a package contributes.** `resolve()` is run over packages that declare their resources
//      four ways - a `pi` manifest with globs, a `pi` manifest with plain paths, the convention
//      directories with their own ignore files, and an object-form filter with `+`/`-`/`!` patterns and
//      an `autoload: false` delta - and the whole `ResolvedPaths` is recorded per scenario, with every
//      resource's provenance and enabled state.
//   3. **What a directory scan skips.** The tree carries `.gitignore`, `.ignore` and `.fdignore` files
//      (including a nested one and a CRLF one), dot directories, `node_modules`, a `SKILL.md` that
//      stops the recursion, and a `.agents/skills` tree; the skills, prompts and themes lists record
//      which of them survived.
//   4. **What a command would run.** Install/update paths need npm and the network, so nothing here
//      fakes npm: the scenarios that fail install an npm package point `npmCommand` at a node script
//      that records its own argv and cwd and exits non-zero. The fixture therefore holds the command
//      the original built - the exact flags, the install root, the scope - and the failure text the
//      manager classifies it into.
//
// Everything path-shaped is recorded with the temporary root replaced by `<root>`, and the home
// directory is `<root>/home` (the original reads `HOME` for `~/.agents/skills`), so the test rebuilds
// the same tree under its own root and the same substitutions hold.
//
// Recorded lists are sorted by path. The order within one precedence rank comes from `readdirSync`,
// which is the filesystem's, so it is not a property of either implementation; precedence itself is
// asserted through the metadata that survives a duplicate path (the "first wins" rule picks the
// highest precedence) and by the module's own unit test of `resourcePrecedenceRank`, which is private
// in the original and so cannot be recorded here.
//
// Usage: node tools/gen-golden.mjs coding_agent_package_manager \
//   crates/dpi-coding-agent/tests/repro/fixtures/coding_agent_package_manager.json
// or, since this suite is not registered in tools/gen-golden.mjs:
//   node tools/suites/coding_agent_package_manager.mjs > \
//     crates/dpi-coding-agent/tests/fixtures/coding_agent_package_manager.json

import { existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";

const REPOSITORY_ROOT = "/home/malachi/pi";
const SRC = `${REPOSITORY_ROOT}/packages/coding-agent/src`;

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

const ROOT = realpathSync(mkdtempSync(join(tmpdir(), "pi-pm-")));
const HOME = join(ROOT, "home");
const AGENT = join(ROOT, "agent");
const PROJECT = join(ROOT, "project");
const STUB_LOG = join(ROOT, "stub-log.json");
const STUB = join(ROOT, "npm-stub.cjs");

process.env.HOME = HOME;
process.env.PI_CODING_AGENT_DIR = AGENT;

const { DefaultPackageManager } = await import(`${SRC}/core/package-manager.ts`);
const { SettingsManager } = await import(`${SRC}/core/settings-manager.ts`);
const { formatPackageInstallWarning } = await import(`${SRC}/core/resource-loader.ts`);
const cli = await import(`${SRC}/package-manager-cli.ts`);

/** Replaces the temporary root with `<root>` so the fixture outlives this run. */
function strip(value) {
	return JSON.parse(JSON.stringify(value).replaceAll(ROOT, "<root>"));
}

/** Writes `files` (relative path -> text) under `root`. */
function writeTree(root, files) {
	for (const [path, text] of Object.entries(files)) {
		const full = join(root, path);
		mkdirSync(dirname(full), { recursive: true });
		writeFileSync(full, text);
	}
}

const skill = (name, description) => `---\nname: ${name}\ndescription: ${description}\n---\n\n# ${name}\n`;

// The tree every scenario resolves against. Directories that a scenario's settings do not name are
// still discovered by the auto-discovery pass, which is the point: it runs in every scenario.
const TREE = {
	// A package that declares its resources in a `pi` manifest, with one glob entry.
	"agent/pkg-manifest/package.json": JSON.stringify({
		name: "pkg-manifest",
		version: "1.0.0",
		pi: {
			extensions: ["ext/*.ts", "ext/*.js"],
			skills: ["skills"],
			prompts: ["prompts/p.md"],
			themes: ["themes/t.json"],
			changelogPath: "CHANGELOG.md",
		},
	}),
	"agent/pkg-manifest/ext/a.ts": "export default 1;\n",
	"agent/pkg-manifest/ext/b.js": "module.exports = 1;\n",
	"agent/pkg-manifest/ext/notes.md": "not an extension\n",
	"agent/pkg-manifest/ext/skip.tmp.ts": "export default 2;\n",
	"agent/pkg-manifest/skills/one/SKILL.md": skill("one", "First skill"),
	"agent/pkg-manifest/skills/two/SKILL.md": skill("two", "Second skill"),
	"agent/pkg-manifest/skills/loose.md": "---\ndescription: A root markdown file in a manifest skills dir\n---\n",
	"agent/pkg-manifest/prompts/p.md": "prompt p\n",
	"agent/pkg-manifest/prompts/other.md": "prompt other\n",
	"agent/pkg-manifest/themes/t.json": "{}\n",
	"agent/pkg-manifest/themes/other.json": "{}\n",
	"agent/pkg-manifest/CHANGELOG.md": "# Changelog\n",
	"agent/pkg-manifest/README.md": "# Readme\n",

	// A package with no manifest: the four convention directories, with ignore files.
	"agent/pkg-convention/extensions/top.ts": "export default 1;\n",
	"agent/pkg-convention/extensions/top.js": "module.exports = 1;\n",
	"agent/pkg-convention/extensions/ignored.ts": "export default 3;\n",
	"agent/pkg-convention/extensions/.gitignore": "ignored.ts\nnested/\n*.tmp.ts\n!keep.tmp.ts\n",
	"agent/pkg-convention/extensions/keep.tmp.ts": "export default 4;\n",
	"agent/pkg-convention/extensions/.hidden.ts": "export default 5;\n",
	"agent/pkg-convention/extensions/nested/deep.ts": "export default 6;\n",
	"agent/pkg-convention/extensions/.ignore": "*.js\n",
	"agent/pkg-convention/extensions/fd/shown.ts": "export default 7;\n",
	"agent/pkg-convention/extensions/fd/.fdignore": "shown.ts\n",
	"agent/pkg-convention/extensions/node_modules/dep/index.ts": "export default 8;\n",
	"agent/pkg-convention/extensions/pkgindex/package.json": JSON.stringify({
		pi: { extensions: ["./declared.ts"] },
	}),
	"agent/pkg-convention/extensions/pkgindex/declared.ts": "export default 9;\n",
	"agent/pkg-convention/extensions/pkgindex/index.ts": "export default 10;\n",
	"agent/pkg-convention/extensions/withindex/index.ts": "export default 11;\n",
	"agent/pkg-convention/extensions/plain/file.ts": "export default 12;\n",
	"agent/pkg-convention/skills/root.md": "---\ndescription: Root skill file\n---\n",
	"agent/pkg-convention/skills/alpha/SKILL.md": skill("alpha", "Alpha"),
	"agent/pkg-convention/skills/alpha/extra.md": "---\ndescription: Sibling of a SKILL.md\n---\n",
	"agent/pkg-convention/skills/beta/SKILL.md": skill("beta", "Beta"),
	"agent/pkg-convention/skills/beta/nested/SKILL.md": skill("nested", "Under a skill"),
	"agent/pkg-convention/skills/crlf/.gitignore": "crlf/\r\nkept.md\r\n",
	"agent/pkg-convention/skills/crlf/crlf/SKILL.md": skill("crlf", "Ignored by a CRLF file"),
	"agent/pkg-convention/skills/crlf/kept.md": "---\ndescription: Ignored by the second CRLF line\n---\n",
	"agent/pkg-convention/prompts/one.md": "one\n",
	"agent/pkg-convention/prompts/two.md": "two\n",
	"agent/pkg-convention/prompts/skip.json": "{}\n",
	"agent/pkg-convention/themes/one.json": "{}\n",
	"agent/pkg-convention/themes/skip.md": "not a theme\n",
	"agent/pkg-convention/CHANGELOG.md": "# Convention changelog\n",

	// A manifest that lists only metadata: the convention directories still decide the resources.
	"agent/pkg-metadata-only/package.json": JSON.stringify({
		pi: { changelogPath: "docs/CHANGELOG.md" },
	}),
	"agent/pkg-metadata-only/docs/CHANGELOG.md": "# Metadata only\n",
	"agent/pkg-metadata-only/extensions/e.ts": "export default 1;\n",
	"agent/pkg-metadata-only/themes/t.json": "{}\n",

	// A changelog that escapes the package root is refused.
	"agent/pkg-changelog-outside/package.json": JSON.stringify({
		pi: { themes: ["t.json"], changelogPath: "../outside-changelog.md" },
	}),
	"agent/pkg-changelog-outside/t.json": "{}\n",
	"agent/outside-changelog.md": "# Outside\n",

	// A manifest entry whose glob names a directory that holds only files the scan would skip.
	"agent/pkg-glob/package.json": JSON.stringify({
		pi: { prompts: ["sub/*.md", "deep/**/*.md", "exact.md", "gone*.md"] },
	}),
	"agent/pkg-glob/sub/a.md": "sub a\n",
	"agent/pkg-glob/sub/deeper/b.md": "sub deeper b\n",
	"agent/pkg-glob/deep/c.md": "deep c\n",
	"agent/pkg-glob/deep/more/d.md": "deep more d\n",
	"agent/pkg-glob/exact.md": "exact\n",
	"agent/pkg-glob/other.md": "not listed\n",

	// Installed packages the source scenarios observe: an npm install and a checkout that exist.
	"agent/npm/node_modules/@scope/name/package.json": JSON.stringify({
		name: "@scope/name",
		version: "1.2.3",
	}),
	"agent/npm/node_modules/@scope/filtered/package.json": JSON.stringify({
		name: "@scope/filtered",
		version: "2.0.0",
	}),
	"agent/git/github.com/user/repo/package.json": JSON.stringify({ name: "repo", version: "0.1.0" }),

	// The same package name in both scopes, at two different paths: identity is the resolved path.
	"agent/dup-pkg/skills/dup/SKILL.md": skill("dup", "The user's copy"),
	"project/.pi/dup-pkg/skills/dup/SKILL.md": skill("dup", "The project's copy"),

	// A project-local package, referenced by a relative settings entry.
	"project/local-pkg/skills/local/SKILL.md": skill("local", "A project-local skill"),
	"project/local-pkg/prompts/local.md": "local prompt\n",

	// The user's own resource directories.
	"agent/skills/user-root.md": "---\ndescription: A user skill file\n---\n",
	"agent/skills/user-skill/SKILL.md": skill("user-skill", "A user skill"),
	"agent/prompts/user.md": "user prompt\n",
	"agent/themes/user.json": "{}\n",
	"agent/extensions/user.ts": "export default 1;\n",

	// Project resource directories.
	"project/.pi/skills/project-skill/SKILL.md": skill("project-skill", "A project skill"),
	"project/.pi/prompts/project.md": "project prompt\n",
	"project/.pi/themes/project.json": "{}\n",
	"project/.pi/extensions/project.ts": "export default 1;\n",

	// `.agents/skills`: the user's own, and one inside a nested project directory.
	"home/.agents/skills/home-skill/SKILL.md": skill("home-skill", "The user's agents skill"),
	"project/.git/HEAD": "ref: refs/heads/main\n",
	"project/.agents/skills/project-agents/SKILL.md": skill("project-agents", "Project agents skill"),
	"project/sub/.agents/skills/nested-agents/SKILL.md": skill("nested-agents", "A nested agents skill"),
};

// The stub npm: it records what it was asked to run, then exits with the code the scenario names.
const STUB_SOURCE = `const { appendFileSync, readFileSync } = require("node:fs");
const { log, exit } = JSON.parse(readFileSync(process.argv[2], "utf8"));
appendFileSync(log, JSON.stringify({ args: process.argv.slice(3), cwd: process.cwd() }) + "\\n");
process.exit(exit);
`;

writeTree(ROOT, TREE);
writeFileSync(STUB, STUB_SOURCE);

/** The stub's log path and exit code, as a file: a test process cannot set the environment. */
const STUB_CONFIG = join(ROOT, "stub-config.json");
function configureStub(exitCode) {
	writeFileSync(STUB_CONFIG, JSON.stringify({ log: STUB_LOG, exit: exitCode }));
}

configureStub(0);

/** Every `${ROOT}`-relative file the fixture needs written, as the tree plus the stub. */
const fixtureTree = [
	...Object.entries(TREE).map(([path, text]) => ({ path, text })),
	{ path: "npm-stub.cjs", text: STUB_SOURCE },
];

/** Writes the two settings documents for a scenario and returns a manager over them. */
function managerFor({ global = {}, project = {}, trusted = true, builtinExtensions = [] }) {
	writeFileSync(join(AGENT, "settings.json"), JSON.stringify(global));
	mkdirSync(join(PROJECT, ".pi"), { recursive: true });
	writeFileSync(join(PROJECT, ".pi", "settings.json"), JSON.stringify(project));
	const settingsManager = SettingsManager.create(PROJECT, AGENT, { projectTrusted: trusted });
	const manager = new DefaultPackageManager({
		cwd: PROJECT,
		agentDir: AGENT,
		settingsManager,
		builtinExtensions,
	});
	return { manager, settingsManager };
}

/** The precedence a resource's metadata implies, recorded through `source`/`scope`/`origin` instead. */
function toRecord(resource) {
	return {
		path: resource.path,
		enabled: resource.enabled,
		metadata: resource.metadata,
	};
}

/** A resolved list sorted by path, which is the only stable order across filesystems. */
function recordList(resourceList) {
	return [...resourceList].map(toRecord).sort((left, right) => (left.path < right.path ? -1 : left.path > right.path ? 1 : 0));
}

function recordResolved(resolved) {
	return {
		extensions: recordList(resolved.extensions),
		skills: recordList(resolved.skills),
		prompts: recordList(resolved.prompts),
		themes: recordList(resolved.themes),
		installFailures: resolved.installFailures ?? [],
	};
}

function resetStubLog() {
	writeFileSync(STUB_LOG, "");
}

function readStubLog() {
	return readFileSync(STUB_LOG, "utf8")
		.split("\n")
		.filter(Boolean)
		.map((line) => JSON.parse(line))
		.map((entry) => ({ ...entry, cwd: entry.cwd === process.cwd() ? "<cwd>" : entry.cwd }));
}

/** Every `install` argv a scenario's managed npm root would receive, without the real npm. */
function npmCommand(manager) {
	return ["node", STUB, "--", manager];
}

const scenarios = [];
async function resolveScenario(scenario) {
	const { manager } = managerFor(scenario);
	const resolved = await manager.resolve();
	scenarios.push({
		name: scenario.name,
		settings: strip({
			global: scenario.global ?? {},
			project: scenario.project ?? {},
			trusted: scenario.trusted !== false,
		}),
		builtinExtensions: scenario.builtinExtensions ?? [],
		expect: strip(recordResolved(resolved)),
	});
}

// One scenario per decision the resolver makes.
await resolveScenario({ name: "empty" });
await resolveScenario({
	name: "manifest-package",
	global: { packages: ["./pkg-manifest"] },
});
await resolveScenario({
	name: "convention-package",
	global: { packages: ["./pkg-convention"] },
});
await resolveScenario({
	name: "metadata-only-manifest",
	global: { packages: ["./pkg-metadata-only"] },
});
await resolveScenario({
	name: "changelog-outside-the-root",
	global: { packages: ["./pkg-changelog-outside"] },
});
await resolveScenario({
	name: "manifest-globs",
	global: { packages: ["./pkg-glob"] },
});
await resolveScenario({
	name: "untrusted-project",
	project: { packages: ["../local-pkg"] },
	trusted: false,
});
await resolveScenario({
	name: "project-local-package",
	project: { packages: ["../local-pkg"] },
});
await resolveScenario({
	name: "same-package-both-scopes",
	global: { packages: ["./dup-pkg"] },
	project: { packages: ["./dup-pkg"] },
});
await resolveScenario({
	name: "dedupe-by-source-not-by-path",
	global: { packages: ["./pkg-manifest"] },
	project: { packages: ["../../agent/pkg-manifest"] },
});
await resolveScenario({
	name: "filter-plain-patterns",
	global: {
		packages: [
			{
				source: "./pkg-convention",
				extensions: ["*.ts"],
				skills: ["alpha", "!beta"],
				prompts: ["one.md"],
				themes: [],
			},
		],
	},
});
await resolveScenario({
	name: "filter-override-patterns",
	global: {
		packages: [
			{
				source: "./pkg-convention",
				prompts: ["!two.md", "+one.md"],
				themes: ["+th.json"],
			},
		],
	},
});
await resolveScenario({
	name: "autoload-disabled-delta",
	global: { packages: [{ source: "./pkg-convention", skills: ["-skills/alpha"] }] },
	project: {
		packages: [
			{
				source: "../../agent/pkg-convention",
				autoload: false,
				skills: ["-skills/beta", "+skills/alpha"],
			},
		],
	},
});
await resolveScenario({
	name: "settings-entries-and-patterns",
	global: {
		extensions: ["./extensions/user.ts", "-./extensions/user.ts"],
		skills: ["./skills"],
		prompts: ["./prompts"],
		themes: ["./themes"],
	},
	project: {
		extensions: ["./extensions/project.ts"],
		skills: ["./skills", "!project-skill"],
	},
});
await resolveScenario({
	name: "builtin-extensions",
	builtinExtensions: ["mcp", "tool-search"],
});
await resolveScenario({
	name: "builtin-extensions-disabled-by-project",
	builtinExtensions: ["mcp", "tool-search"],
	project: { extensions: ["-builtin:mcp"] },
});
await resolveScenario({
	name: "builtin-extensions-force-included",
	builtinExtensions: ["mcp"],
	global: { extensions: ["-builtin:mcp"] },
	project: { extensions: ["+builtin:mcp"] },
});

// `resolveExtensionSources`: what `-e` and `--extension` load, in each scope.
const extensionSourceScenarios = [];
for (const [name, options] of [
	["user", {}],
	["local", { local: true }],
	["temporary", { temporary: true }],
]) {
	const { manager } = managerFor({});
	const resolved = await manager.resolveExtensionSources(
		["./local-pkg", "builtin:mcp", "./pkg-convention"],
		options,
	);
	extensionSourceScenarios.push({
		name,
		sources: ["./local-pkg", "builtin:mcp", "./pkg-convention"],
		options: { local: options.local ?? false, temporary: options.temporary ?? false },
		expect: strip(recordResolved(resolved)),
	});
}

// `getInstalledPath` and `listConfiguredPackages`: the four source forms, in both scopes.
const sourceScenarios = [];
{
	const configured = {
		global: {
			packages: [
				"npm:@scope/name",
				"npm:plain@1.2.3",
				{ source: "npm:@scope/filtered", skills: ["-x"] },
				"git:github.com/user/repo",
				"https://github.com/user/other",
				"./local-pkg",
				"./does-not-exist",
			],
		},
		project: { packages: ["./local-pkg", "npm:@scope/name"] },
	};
	const { manager } = managerFor(configured);
	sourceScenarios.push({
		name: "configured",
		settings: strip({ global: configured.global, project: configured.project, trusted: true }),
		expect: {
			listConfiguredPackages: strip(manager.listConfiguredPackages()),
			installedPaths: strip(
				["npm:@scope/name", "npm:missing", "git:github.com/user/repo", "./local-pkg", ".", "npm:@scope/filtered"].map(
					(source) => ({
						source,
						user: manager.getInstalledPath(source, "user") ?? null,
						project: manager.getInstalledPath(source, "project") ?? null,
					}),
				),
			),
		},
	});
}

// `addSourceToSettings` / `removeSourceFromSettings`: the settings document each produces.
const mutationScenarios = [];
for (const mutation of [
	{ name: "add-npm", global: { packages: [] }, operation: { kind: "add", source: "npm:@scope/new@1.0.0", local: false } },
	{
		name: "add-existing-with-a-version",
		global: { packages: ["npm:@scope/name"] },
		operation: { kind: "add", source: "npm:@scope/name@2.0.0", local: false },
	},
	{
		name: "add-normalises-a-local-path",
		global: {},
		operation: { kind: "add", source: "./pkg-manifest", local: false },
	},
	{
		name: "add-project-local-path",
		project: { packages: [] },
		operation: { kind: "add", source: "./local-pkg", local: true },
	},
	{
		name: "add-object-form",
		global: { packages: [{ source: "npm:@scope/filtered", skills: ["-x"] }] },
		operation: { kind: "add", source: "npm:@scope/filtered@3.0.0", local: false },
	},
	{
		name: "remove-npm",
		global: { packages: ["npm:@scope/name@1.0.0", "npm:other"] },
		operation: { kind: "remove", source: "npm:@scope/name", local: false },
	},
	{
		name: "remove-absent",
		global: { packages: ["npm:other"] },
		operation: { kind: "remove", source: "npm:@scope/name", local: false },
	},
	{
		name: "remove-git-by-https",
		global: { packages: ["git:github.com/user/repo"] },
		operation: { kind: "remove", source: "https://github.com/user/repo.git", local: false },
	},
	{
		name: "remove-local",
		project: { packages: ["./local-pkg"], trusted: true },
		operation: { kind: "remove", source: "./local-pkg", local: true },
	},
]) {
	const { manager, settingsManager } = managerFor(mutation);
	const changed =
		mutation.operation.kind === "add"
			? manager.addSourceToSettings(mutation.operation.source, { local: mutation.operation.local })
			: manager.removeSourceFromSettings(mutation.operation.source, { local: mutation.operation.local });
	mutationScenarios.push({
		name: mutation.name,
		settings: strip({
			global: mutation.global ?? {},
			project: mutation.project ?? {},
			trusted: mutation.project?.trusted !== false,
		}),
		operation: strip(mutation.operation),
		expect: {
			changed,
			globalPackages: strip(settingsManager.getGlobalSettings().packages ?? []),
			projectPackages: strip(settingsManager.getProjectSettings().packages ?? []),
		},
	});
}

// The install paths: what command the manager builds, in which root, and how a failure is classified.
const installScenarios = [];
for (const scenario of [
	{
		name: "npm-install-fails",
		global: { packages: ["npm:@scope/broken@1.0.0"], npmCommand: ["node", STUB, STUB_CONFIG] },
		exitCode: 3,
	},
	{
		name: "npm-install-fails-with-pnpm-flags",
		global: { packages: ["npm:@scope/broken"], npmCommand: ["node", STUB, STUB_CONFIG, "--", "pnpm"] },
		exitCode: 1,
	},
	{
		name: "npm-install-fails-with-bun-flags",
		global: { packages: ["npm:@scope/broken"], npmCommand: ["node", STUB, STUB_CONFIG, "--", "bun"] },
		exitCode: 0,
	},
	{
		name: "npm-install-offline",
		global: { packages: ["npm:@scope/broken"] },
		offline: true,
		exitCode: 0,
	},
]) {
	resetStubLog();
	configureStub(scenario.exitCode ?? 0);
	// A previous scenario's managed root must not decide this one's install.
	rmSync(join(AGENT, "npm"), { recursive: true, force: true });
	const global = { ...scenario.global };
	if (scenario.offline) process.env.PI_OFFLINE = "1";
	const { manager } = managerFor({ global });
	const events = [];
	manager.setProgressCallback((event) => events.push(event));
	const resolved = await manager.resolve();
	delete process.env.PI_OFFLINE;
	installScenarios.push({
		name: scenario.name,
		settings: strip({ global, project: {}, trusted: true }),
		offline: scenario.offline === true,
		exitCode: scenario.exitCode ?? 0,
		expect: strip({
			...recordResolved(resolved),
			events,
			commands: readStubLog(),
			managedFiles: managedFiles(),
		}),
	});
}

/** The files `ensureNpmProject` wrote, which decide whether npm's install root is well formed. */
function managedFiles() {
	const files = {};
	for (const relative of ["agent/npm/package.json", "agent/npm/.gitignore"]) {
		const full = join(ROOT, relative);
		files[relative] = existsSync(full) ? readFileSync(full, "utf8") : null;
	}
	return files;
}

// `formatPackageInstallWarning`: the one-line startup warning for each failure shape.
const warnings = [
	{ source: "npm:@scope/broken", scope: "user", message: "npm install failed with code 1" },
	{ source: "git:github.com/user/missing", scope: "project", message: "git clone failed with code 128" },
	{ source: "./local", scope: "temporary", message: "Path does not exist: /tmp/x" },
].map((failure) => ({ failure, warning: strip(formatPackageInstallWarning(failure)) }));

// The CLI: what each argv produces, on stdout, on stderr and as an exit code.
const cliScenarios = [];
const cliStub = {
	refresh() {
		return Promise.resolve([]);
	},
};
const cliContext = {
	cwd: PROJECT,
	agentDir: AGENT,
	homeDir: HOME,
	platform: "posix",
	version: "1.2.3",
	installRuntime: {
		packageDir: `${REPOSITORY_ROOT}/packages/coding-agent`,
		execPath: process.execPath,
		isBunBinary: false,
		isBunRuntime: false,
	},
	projectTrusted: true,
	latestRelease: null,
	columns: 80,
	entrypoint: null,
	entryPackageDir: null,
	refreshModelCatalogs: cliStub,
};

/** Puts back the installed packages an earlier scenario may have removed. */
function restoreInstalled() {
	writeTree(ROOT, {
		"agent/npm/node_modules/@scope/name/package.json": JSON.stringify({
			name: "@scope/name",
			version: "1.2.3",
		}),
		"agent/npm/node_modules/@scope/filtered/package.json": JSON.stringify({
			name: "@scope/filtered",
			version: "2.0.0",
		}),
		"agent/git/github.com/user/repo/package.json": JSON.stringify({ name: "repo", version: "0.1.0" }),
	});
}

async function cliScenario(name, args, settings = { global: {}, project: {} }) {
	restoreInstalled();
	writeFileSync(join(AGENT, "settings.json"), JSON.stringify(settings.global ?? {}));
	mkdirSync(join(PROJECT, ".pi"), { recursive: true });
	writeFileSync(join(PROJECT, ".pi", "settings.json"), JSON.stringify(settings.project ?? {}));
	process.chdir(PROJECT);
	configureStub(0);
	resetStubLog();
	const stdout = [];
	const stderr = [];
	const originalOut = process.stdout.write.bind(process.stdout);
	const originalErr = process.stderr.write.bind(process.stderr);
	process.stdout.write = (chunk) => {
		stdout.push(String(chunk));
		return true;
	};
	process.stderr.write = (chunk) => {
		stderr.push(String(chunk));
		return true;
	};
	process.exitCode = undefined;
	let handled;
	try {
		handled = await cli.handlePackageCommand(args, cliContext);
	} finally {
		process.stdout.write = originalOut;
		process.stderr.write = originalErr;
	}
	const offline = process.env.PI_OFFLINE === "1";
	if (process.env.PI_OFFLINE) delete process.env.PI_OFFLINE;
	await new Promise((resolve) => setTimeout(resolve, 100));
	cliScenarios.push({
		name,
		args,
		offline,
		settings: strip({ global: settings.global ?? {}, project: settings.project ?? {} }),
		expect: strip({
			handled,
			exitCode: process.exitCode ?? null,
			stdout: stdout.join(""),
			stderr: stderr.join(""),
			globalAfter: JSON.parse(readFileSync(join(AGENT, "settings.json"), "utf8")),
			projectAfter: JSON.parse(readFileSync(join(PROJECT, ".pi", "settings.json"), "utf8")),
			commands: readStubLog(),
		}),
	});
	process.exitCode = undefined;
}

await cliScenario("not-a-package-command", ["bogus"]);
await cliScenario("list-empty", ["list", "--approve"]);
await cliScenario("list-both-scopes", ["list", "--approve"], {
	global: { packages: ["npm:@scope/name", { source: "npm:@scope/filtered", skills: ["-x"] }] },
	project: { packages: ["./local-pkg"] },
});
await cliScenario("install-help", ["install", "-h"]);
await cliScenario("remove-help", ["remove", "--help"]);
await cliScenario("update-help", ["update", "-h"]);
await cliScenario("list-help", ["list", "-h"]);
await cliScenario("install-missing-source", ["install"]);
await cliScenario("unknown-option", ["install", "--bogus", "x"]);
await cliScenario("unexpected-argument", ["install", "a", "b"]);
await cliScenario("missing-option-value", ["update", "--extension"]);
await cliScenario("conflicting-options", ["update", "--all", "--self"]);
await cliScenario("local-on-list", ["list", "--local"]);
await cliScenario("install-local", ["install", "./local-pkg", "--approve"]);
await cliScenario("remove-absent", ["remove", "npm:@scope/absent", "--approve"], {
	global: { npmCommand: ["node", STUB, STUB_CONFIG] },
});
await cliScenario("update-extensions-no-packages", ["update", "--extensions", "--approve"]);
process.env.PI_OFFLINE = "1";
await cliScenario("update-extensions-offline", ["update", "--extensions", "--approve"], {
	global: { packages: ["npm:@scope/name"] },
});
delete process.env.PI_OFFLINE;

const fixture = {
	root: "<root>",
	tree: fixtureTree,
	resolve: scenarios,
	resolveExtensionSources: extensionSourceScenarios,
	sources: sourceScenarios,
	mutations: mutationScenarios,
	installs: installScenarios,
	warnings: strip(warnings),
	cli: cliScenarios,
};

process.stdout.write(`${JSON.stringify(fixture, null, 1)}\n`);
rmSync(ROOT, { recursive: true, force: true });
