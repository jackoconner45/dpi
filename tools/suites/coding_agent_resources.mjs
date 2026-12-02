// Golden values for the resource loaders: `core/skills.ts` and `core/prompt-templates.ts`.
//
// Both modules are the same shape - scan a directory, parse frontmatter, report what went wrong - and
// both have one decision that is easy to get wrong and observable:
//
//   1. **Precedence.** The loaders run in a fixed order (global, then project, then explicit paths),
//      and a name that two locations claim is a *collision*: the first one loaded wins and the loser is
//      reported with both paths. `skills.ts` deduplicates by real path as well, so the same file
//      reached through two symlinks is loaded once and is **not** a collision.
//   2. **What is validated versus what is fatal.** A skill with an invalid name still loads, with a
//      warning per rule it broke; a skill with no description does not load at all, and neither does a
//      non-`SKILL.md` markdown file with no description. A malformed frontmatter is a warning for a
//      `SKILL.md` and silence for anything else.
//   3. **The ignore rules.** A skills directory is scanned with `.gitignore`, `.ignore` and `.fdignore`
//      honoured, and the patterns are re-anchored to the scanned directory, so a nested `.gitignore`
//      applies to its own subtree. Which SKILL.md files survive that is recorded, not read.
// A malformed frontmatter block is *not* in the fixture: its message comes from `utils/frontmatter.ts`'s
// YAML parser, which is a port of the npm `yaml` package with its own error text (see
// `DEPENDENCY_PORTS`). What the loaders decide about it - a warning naming the file for a `SKILL.md` or
// a template, silence for any other file - is asserted by each module's own unit test instead.
//
//   4. **The template text.** `parseCommandArgs`, `substituteArgs` and `expandPromptTemplate` are pure
//      string functions with quoting, an unclosed-quote fallback and four placeholder forms, so the
//      corpus walks every one including the empty ones.
//
// Everything path-shaped is recorded with the temporary root replaced by `<root>`, so the fixture does
// not name a directory that will not exist later; the test builds the same tree under its own root and
// applies the same substitution.
//
// Ordering: `readdirSync` returns entries in the filesystem's order, which is not a property of either
// implementation. The recorded lists are therefore sorted by a key that does not depend on it (a skill
// by name and path, a diagnostic by message and path, a template by name and path); the *set* and every
// field of it are still compared, and the collision list - whose order is decided by the loaders' order,
// not the filesystem's - is recorded as it came.
//
// Usage: node tools/gen-golden.mjs coding_agent_resources \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_resources.json

import { existsSync, mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";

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

/** Writes `files` (relative path -> text) under `root`. */
function writeTree(root, files) {
	for (const [path, text] of Object.entries(files)) {
		const full = join(root, path);
		mkdirSync(dirname(full), { recursive: true });
		writeFileSync(full, text);
	}
}

const skill = ({ name, description, extra = "" }) => {
	const frontmatter = ["---"];
	if (name !== undefined) frontmatter.push(`name: ${name}`);
	if (description !== undefined) frontmatter.push(`description: ${description}`);
	return `${frontmatter.join("\n")}\n${extra}---\n\n# Body\n`;
};

const SKILL_TREE = {
	"agent/skills/alpha/SKILL.md": skill({ name: "alpha", description: "Alpha skill" }),
	"agent/skills/beta/SKILL.md": skill({ description: "Beta skill without a name" }),
	"agent/skills/gamma/SKILL.md": skill({
		name: "gamma",
		description: "Hidden from the prompt",
		extra: "disable-model-invocation: true\n",
	}),
	"agent/skills/delta/SKILL.md": skill({
		name: "delta",
		description: "Disabled as a string, not a boolean",
		extra: 'disable-model-invocation: "true"\n',
	}),
	"agent/skills/Bad_Name/SKILL.md": skill({ name: "Bad_Name", description: "Upper case and an underscore" }),
	"agent/skills/leading/SKILL.md": skill({ name: "-leading", description: "Starts with a hyphen" }),
	"agent/skills/trailing/SKILL.md": skill({ name: "trailing-", description: "Ends with a hyphen" }),
	"agent/skills/consecutive/SKILL.md": skill({ name: "consec--utive", description: "Consecutive hyphens" }),
	"agent/skills/longname/SKILL.md": skill({ name: "a".repeat(65), description: "A name that is too long" }),
	"agent/skills/longdesc/SKILL.md": skill({ name: "longdesc", description: "d".repeat(1025) }),
	"agent/skills/nodesc/SKILL.md": skill({ name: "nodesc" }),
	"agent/skills/emptydesc/SKILL.md": skill({ name: "emptydesc", description: '""' }),
	"agent/skills/spacedesc/SKILL.md": skill({ name: "spacedesc", description: '"   "' }),
	"agent/skills/top.md": "---\nname: root-file\ndescription: A root-level skill file\n---\n\n# Body\n",
	"agent/skills/nodescroot.md": "# No frontmatter\n\nJust a body.\n",
	// Malformed frontmatter in a file that is not a `SKILL.md`: silent, because the file is only
	// considered when it has a description and there is none to read.
	"agent/skills/broken-root.md": "---\nname: [unclosed\n---\n\n# Body\n",
	"agent/skills/.gitignore": "# a comment\nsecret.md\nignored/\n*.tmp.md\n!keep.md\n",
	"agent/skills/secret.md": "---\ndescription: Ignored by .gitignore\n---\n",
	"agent/skills/keep.md": "---\ndescription: Re-included by a negation\n---\n",
	"agent/skills/thing.tmp.md": "---\ndescription: Ignored by a glob\n---\n",
	"agent/skills/ignored/SKILL.md": skill({ name: "ignored", description: "Inside an ignored directory" }),
	"agent/skills/plain-nested/SKILL.md": skill({ name: "plain-nested", description: "A nested skill" }),
	"agent/skills/nested/deep/SKILL.md": skill({ name: "deep", description: "Found by recursion" }),
	"agent/skills/nested/.gitignore": "deep/\n",
	"agent/skills/nested/kept/SKILL.md": skill({ name: "kept", description: "Not matched by the nested rule" }),
	"agent/skills/node_modules/pkg/SKILL.md": skill({ name: "from-modules", description: "Skipped by name" }),
	"agent/skills/.hidden/SKILL.md": skill({ name: "hidden-dir", description: "Skipped by the dot rule" }),
	// A directory with SKILL.md stops the recursion, so its sibling markdown is not a skill.
	"agent/skills/root-skill/SKILL.md": skill({ name: "root-skill", description: "Stops the recursion" }),
	"agent/skills/root-skill/sibling.md": "---\ndescription: Not loaded\n---\n",
	// `.ignore` and `.fdignore` are read as well as `.gitignore`.
	"agent/skills/fd/SKILL.md": skill({ name: "fd-skill", description: "Ignored by .fdignore" }),
	"agent/skills/.fdignore": "fd/\n",
	"agent/skills/ig/SKILL.md": skill({ name: "ig-skill", description: "Ignored by .ignore" }),
	"agent/skills/.ignore": "ig/\n",
	// A CRLF ignore file, in a subdirectory so its patterns are re-anchored to that subtree.
	"agent/skills/crlf-ignore/.gitignore": "crlf/\r\nkept.md\r\n",
	"agent/skills/crlf-ignore/crlf/SKILL.md": skill({
		name: "crlf-skill",
		description: "Ignored by a CRLF file",
	}),
	"agent/skills/crlf-ignore/kept.md": "---\nname: crlf-kept\ndescription: Ignored by the second CRLF line\n---\n",

	// Project scope: `alpha` collides with the user's.
	"project/.pi/skills/alpha/SKILL.md": skill({ name: "alpha", description: "Project alpha" }),
	"project/.pi/skills/project-only/SKILL.md": skill({
		name: "project-only",
		description: "Project only",
	}),

	// Explicit paths.
	"explicit/dir/SKILL.md": skill({ name: "explicit-dir", description: "An explicit directory" }),
	"explicit/dir/notes.md": "---\ndescription: A root file in an explicit directory\n---\n",
	"explicit/one.md": "---\nname: explicit-file\ndescription: An explicit file\n---\n",
	"explicit/nodesc.md": "# A body, no description\n",
	"explicit/readme.txt": "not markdown\n",
};

const template = ({ description, hint, body }) => {
	const lines = ["---"];
	if (description !== undefined) lines.push(`description: ${description}`);
	if (hint !== undefined) lines.push(`argument-hint: ${hint}`);
	return `${lines.join("\n")}\n---\n\n${body}\n`;
};

const LONG_FIRST_LINE = "x".repeat(80);

const TEMPLATE_TREE = {
	"agent/prompts/review.md": template({
		description: "Review the current diff",
		hint: '"<file> <focus>"',
		body: "Review $1 with focus on $2. All: $ARGUMENTS",
	}),
	"agent/prompts/first-line.md": "No frontmatter here.\nThe first line of the body, not the title.\n",
	"agent/prompts/long-first-line.md": `${LONG_FIRST_LINE}\n`,
	"agent/prompts/exactly-sixty.md": `${"y".repeat(60)}\n`,
	"agent/prompts/sixty-one.md": `${"z".repeat(61)}\n`,
	"agent/prompts/blank-first-line.md": "\n\n\n   \nThe first non-blank line.\n",
	"agent/prompts/empty-description.md": "---\ndescription: \"\"\nargument-hint: <hint>\n---\n\n# Body\n",
	"agent/prompts/empty-hint.md": "---\ndescription: Has a hint\nargument-hint: \"\"\n---\n\n# Body\n",
	"agent/prompts/not-markdown.txt": "ignored\n",
	"agent/prompts/nested/inner.md": template({ description: "Not loaded, no recursion" }),
	"agent/prompts/sub/ignored.md": "---\ndescription: A prompt in a subdirectory\n---\n",

	// Project scope: `review` collides with the user's, and prompts do not deduplicate by name.
	"project/.pi/prompts/review.md": template({ description: "Project review", body: "Review it." }),
	"project/.pi/prompts/plan.md": template({ description: "Plan the work", hint: "<goal>", body: "Plan $@" }),

	"tpl-explicit/a.md": template({ description: "An explicit file", body: "# Body" }),
	"tpl-explicit/dir/b.md": template({ description: "In an explicit directory", body: "# Body" }),
	"tpl-explicit/notmd.txt": "ignored\n",
};

/** Replaces the temporary root with `<root>` so the fixture is portable. */
function portable(root) {
	const prefix = root.endsWith("/") ? root : `${root}/`;
	return (value) =>
		typeof value === "string"
			? value.split(prefix).join("<root>/").split(root).join("<root>")
			: value;
}

/** A `SourceInfo` as the recorded object, with paths made portable. */
function sourceInfo(info, portablePath) {
	return {
		path: portablePath(info.path),
		source: info.source,
		scope: info.scope,
		origin: info.origin,
		baseDir: info.baseDir === undefined ? null : portablePath(info.baseDir),
		changelogPath: info.changelogPath === undefined ? null : portablePath(info.changelogPath),
	};
}

function diagnostic(entry, portablePath) {
	const out = { type: entry.type, message: portablePath(entry.message) };
	if (entry.path !== undefined) out.path = portablePath(entry.path);
	if (entry.collision !== undefined) {
		out.collision = {
			resourceType: entry.collision.resourceType,
			name: entry.collision.name,
			winnerPath: portablePath(entry.collision.winnerPath),
			loserPath: portablePath(entry.collision.loserPath),
		};
	}
	return out;
}

const byNamePath = (left, right) =>
	left.name.localeCompare(right.name) || left.filePath.localeCompare(right.filePath);
const byMessagePath = (left, right) =>
	(left.message ?? "").localeCompare(right.message ?? "") ||
	(left.path ?? "").localeCompare(right.path ?? "");

export async function generate() {
	const SKILLS = await import(`${REPOSITORY_ROOT}/packages/coding-agent/src/core/skills.ts`);
	const TEMPLATES = await import(
		`${REPOSITORY_ROOT}/packages/coding-agent/src/core/prompt-templates.ts`
	);

	const root = realpathSync(mkdtempSync(join(tmpdir(), "pi-resources-")));
	try {
		writeTree(root, SKILL_TREE);
		writeTree(root, TEMPLATE_TREE);

		const portablePath = portable(root);
		// `agentDir` is the agent's config directory, and the loader appends `skills/` itself: the
		// skills live under `agent/skills/`, which is why the tree above is written there.
		const agentDir = join(root, "agent");
		const cwd = join(root, "project");
		const templateAgentDir = join(root, "agent");
		const templateCwd = join(root, "project");

		// --- skills ---------------------------------------------------------------------------

		const recordSkills = (result) => {
			const skills = result.skills
				.map((entry) => ({
					name: entry.name,
					description: entry.description,
					filePath: portablePath(entry.filePath),
					baseDir: portablePath(entry.baseDir),
					sourceInfo: sourceInfo(entry.sourceInfo, portablePath),
					disableModelInvocation: entry.disableModelInvocation,
				}))
				.sort(byNamePath);
			const diagnostics = result.diagnostics
				.map((entry) => diagnostic(entry, portablePath))
				.sort(byMessagePath);
			return { skills, diagnostics };
		};

		const defaults = recordSkills(
			SKILLS.loadSkills({ cwd, agentDir, skillPaths: [], includeDefaults: true }),
		);

		const explicit = recordSkills(
			SKILLS.loadSkills({
				cwd,
				agentDir,
				skillPaths: [
					join(root, "explicit/dir"),
					join(root, "explicit/one.md"),
					join(root, "explicit/nodesc.md"),
					join(root, "explicit/readme.txt"),
					join(root, "explicit/missing"),
				],
				includeDefaults: false,
			}),
		);

		// `includeDefaults: false` is what decides whether an explicit path that happens to be the
		// default directory is labelled `user`/`project` or `path`.
		const nestedDefaultPath = recordSkills(
			SKILLS.loadSkills({
				cwd,
				agentDir,
				skillPaths: [join(root, "agent", "skills"), join(cwd, ".pi/skills/alpha")],
				includeDefaults: false,
			}),
		);
		const nestedDefaultPathWithDefaults = recordSkills(
			SKILLS.loadSkills({
				cwd,
				agentDir,
				skillPaths: [join(root, "agent", "skills"), join(cwd, ".pi/skills/alpha")],
				includeDefaults: true,
			}),
		);

		const singleDir = recordSkills(SKILLS.loadSkillsFromDir({ dir: agentDir, source: "user" }));
		const missingDir = recordSkills(
			SKILLS.loadSkillsFromDir({ dir: join(root, "nope"), source: "path" }),
		);

		// The prompt block, over the defaults plus one hidden skill.
		const skillsForPrompt = defaults.skills.map((entry) => ({
			name: entry.name,
			description: entry.description,
			filePath: entry.filePath,
			disableModelInvocation: entry.disableModelInvocation,
		}));
		const prompts = ["read", "bash", "indirect"].map((reader) => ({
			reader,
			text: SKILLS.formatSkillsForPrompt(skillsForPrompt, reader),
		}));
		// A list where every skill is hidden is the empty string, not a block with no entries.
		const allHidden = SKILLS.formatSkillsForPrompt(
			skillsForPrompt.filter((entry) => entry.disableModelInvocation),
			"read",
		);
		// The XML escaping, over a name and description that carry all five characters.
		const escaping = SKILLS.formatSkillsForPrompt(
			[
				{
					name: "a&b",
					description: "<c> \"d\" 'e'",
					filePath: "/p&q/SKILL.md",
					disableModelInvocation: false,
				},
			],
			"read",
		);

		// --- prompt templates -----------------------------------------------------------------

		const recordTemplates = (result) => ({
			templates: result.templates
				.map((entry) => ({
					name: entry.name,
					description: entry.description,
					argumentHint: entry.argumentHint === undefined ? null : entry.argumentHint,
					content: entry.content,
					filePath: portablePath(entry.filePath),
					sourceInfo: sourceInfo(entry.sourceInfo, portablePath),
				}))
				.sort(byNamePath),
			diagnostics: result.diagnostics
				.map((entry) => diagnostic(entry, portablePath))
				.sort(byMessagePath),
		});

		const templateDefaults = recordTemplates(
			TEMPLATES.loadPromptTemplates({
				cwd: templateCwd,
				agentDir: templateAgentDir,
				promptPaths: [],
				includeDefaults: true,
			}),
		);
		const templateExplicit = recordTemplates(
			TEMPLATES.loadPromptTemplates({
				cwd: templateCwd,
				agentDir: templateAgentDir,
				promptPaths: [
					join(root, "tpl-explicit/dir"),
					join(root, "tpl-explicit/a.md"),
					join(root, "tpl-explicit/notmd.txt"),
					join(root, "explicit/missing"),
				],
				includeDefaults: false,
			}),
		);

		// The pure string functions, over a corpus that walks every placeholder form.
		const argCorpora = [
			"",
			"   ",
			"one",
			"one two",
			'one "two three" four',
			"one 'two three' four",
			'one "two \\"three\\"" four',
			"one 'two \\'three\\'' four",
			'one "unclosed',
			"one 'unclosed",
			"one \"\" two",
			"one '' two",
			"apostrophe's inside",
			"trailing   ",
			"\\\"quoted\\\"",
			'pre"quoted"',
			"tab\tseparated\twords",
			"newline\nseparated",
			'"a b" c "d e"',
		];
		const substitutions = [
			{ content: "$1", args: ["a", "b"] },
			{ content: "$2", args: ["a", "b"] },
			{ content: "$3", args: ["a", "b"] },
			{ content: "$0", args: ["a"] },
			{ content: "$@", args: ["a", "b"] },
			{ content: "$ARGUMENTS", args: ["a", "b"] },
			{ content: "${1:-default}", args: [] },
			{ content: "${2:-default}", args: ["a"] },
			{ content: "${1:-default}", args: ["a"] },
			{ content: "${@:-default}", args: [] },
			{ content: "${@:-default}", args: ["a"] },
			{ content: "${ARGUMENTS:-all}", args: [] },
			{ content: "${ARGUMENTS:-all}", args: ["x", "y"] },
			{ content: "${@:2}", args: ["a", "b", "c"] },
			{ content: "${@:0}", args: ["a", "b"] },
			{ content: "${@:5}", args: ["a"] },
			{ content: "${@:1:2}", args: ["a", "b", "c"] },
			{ content: "${@:2:5}", args: ["a", "b", "c"] },
			{ content: "${@:2:0}", args: ["a", "b"] },
			{ content: "${1:-$2}", args: ["a", "b"] },
			{ content: "$1 and $2", args: ["x"] },
			{ content: "no placeholders", args: ["x"] },
			{ content: "${unknown}", args: ["x"] },
			{ content: "$5$6", args: ["a"] },
			{ content: "cost: $", args: [] },
			{ content: "$1$1", args: ["a"] },
			{ content: "a$1b$2c", args: ["1", "2"] },
			{ content: "${1:--dash}", args: [] },
			{ content: "${1:-}", args: [] },
			{ content: "${@:1:}", args: ["a"] },
			{ content: "${@:-}", args: [] },
		];
		const expansions = [
			{ text: "/review", names: ["review"] },
			{ text: "/review src/a.ts", names: ["review"] },
			{ text: "/review  spaced  args  ", names: ["review"] },
			{ text: "/unknown", names: ["review"] },
			{ text: "not a command", names: ["review"] },
			{ text: "/", names: ["review"] },
			{ text: "/review\nsecond line", names: ["review"] },
			{ text: "/multi with $1", names: ["multi"] },
			{ text: "/review x", names: [] },
		];

		return {
			// The tree as written, so the test rebuilds exactly these files rather than a hand-copied
			// approximation: the tree is the loaders' input.
			tree: Object.entries({ ...SKILL_TREE, ...TEMPLATE_TREE }).map(([path, text]) => ({
				path,
				text,
			})),
			skills: {
				defaults,
				explicit,
				nestedDefaultPath,
				nestedDefaultPathWithDefaults,
				singleDir,
				missingDir,
				prompts,
				allHidden,
				escaping,
			},
			templates: {
				defaults: templateDefaults,
				explicit: templateExplicit,
				parseCommandArgs: argCorpora.map((input) => ({
					input,
					args: TEMPLATES.parseCommandArgs(input),
				})),
				substituteArgs: substitutions.map(({ content, args }) => ({
					content,
					args,
					result: TEMPLATES.substituteArgs(content, args),
				})),
				expand: expansions.map(({ text, names }) => ({
					text,
					names,
					// The templates are synthesized here so the expansion depends only on `text`: a
					// `content` that is itself a placeholder proves substitution is not recursive.
					result: TEMPLATES.expandPromptTemplate(
						text,
						[
							{ name: "review", content: "REVIEW $@", description: "", filePath: "/t/review.md", sourceInfo: { path: "/t/x.md", source: "local", scope: "temporary", origin: "top-level", baseDir: null, changelogPath: null } },
							{ name: "multi", content: "M($1)", description: "", filePath: "/t/multi.md", sourceInfo: { path: "/t/x.md", source: "local", scope: "temporary", origin: "top-level", baseDir: null, changelogPath: null } },
						].filter((template) => names.includes(template.name)),
					),
				})),
			},
		};
	} finally {
		rmSync(root, { recursive: true, force: true });
	}
}
