// Brand substitution for recorded oracle fixtures.
//
// The port is `dpi`; the TypeScript it records from is `pi`. Every fixture is produced by running the
// original, so it carries `pi` wherever the original names itself: the user agent, the attribution
// identity, the environment variables, the agent directory and the telemetry keys. The port emits
// `dpi` in those places, so a recording is substituted before it is written.
//
// The rules are structural, never a blanket word replacement. A whole-word `pi` -> `dpi` pass would
// also rewrite things that are not this product's name:
//
//   * `pi-messages`, `pi-decision`, `pi-virtual` are *wire* API ids; the gateway is Pi's, so the id
//     stays.
//   * `https://pi.dev/...` addresses external services (OAuth, the installer, the session viewer).
//   * `pi-subagents`, `pi-goal-x`, `@narumitw/pi-usage` are third-party packages in recorded output.
//   * `pi` and `Pi` are LaTeX commands in the markdown and latex fixtures.
//   * a markdown corpus is input text, not the product's name.
//   * an attribution object in a `mergeClientIdentity` case is *input* to a generic function; the
//     expectation derives from it, so renaming one side only would break the case. That is why the
//     product's own identity (its constant) is a separate profile, applied only where the recording
//     is the constant itself.
//
// Profiles:
//   * `structural` (default): everything the port emits around its name.
//   * `identity`: additionally the attribution constant's `name` and `url`, for a fixture whose
//     recorded identity *is* the constant (the agent's default identity).
//   * `words`: for a fixture whose recording is the product's rendered text (help output, notices),
//     where the standalone word is the name. See `WORD_SUITES`.
//
// Usage:
//   node tools/brand-fixtures.mjs            rewrite every fixture
//   node tools/brand-fixtures.mjs --check    exit 1 when a fixture is not substituted
//   node tools/brand.mjs --check <file>...   same, for named files

import { readFileSync } from "node:fs";

/** Tokens that name something other than the product and must survive substitution. */
const KEEP = [
	"pi-messages",
	"pi-decision",
	"pi-virtual",
	"pi-gateway",
	"pi-subagents",
	"pi-goal-x",
	"pi-usage",
	"pi-durable",
];

const ATTRIBUTION_URL = "https://github.com/jackoconner45/dpi";

const KEEP_PATTERN = KEEP.join("|");

/**
 * Holds escaped line breaks behind placeholders.
 *
 * A recording is JSON text, so a line break is the two characters `\` and `n`. The `n` is a word
 * character, which would hide a following `Pi`/`PI_` from a word-boundary rule. Replacing the escape
 * with a non-word placeholder first makes the rules see the boundary a reader sees.
 */
function holdEscapes(text) {
	const held = [];
	const out = text.replace(/\\[ntr]/g, (escape) => {
		held.push(escape);
		return `\u0004${held.length - 1}\u0004`;
	});
	return { out, release: (value) => value.replace(/\u0004(\d+)\u0004/g, (_, index) => held[Number(index)]) };
}

/** Holds the protected tokens behind NUL-delimited placeholders. */
function hold(text) {
	const held = [];
	const out = text.replace(new RegExp(KEEP_PATTERN, "g"), (token) => {
		held.push(token);
		return `\u0000${held.length - 1}\u0000`;
	});
	return { out, release: (value) => value.replace(/\u0000(\d+)\u0000/g, (_, index) => held[Number(index)]) };
}

/** The rules every fixture gets: the port's own names and paths. */
function structural(text) {
	const { out: unescaped, release: releaseEscapes } = holdEscapes(text);
	// The extension API namespace is mapped before the keep-list is held: a scope-qualified
	// `@earendil-works/pi-durable` is an alias the port resolves, while a bare `pi-durable` is a
	// third-party package name that must survive.
	const scoped = unescaped.replace(/@(?:earendil-works|mariozechner)\/pi-/g, "@dpi/");
	const { out, release } = hold(scoped);
	let value = out
		// The user agent: `<name>/<version> (...)`, an empty version, and the short form.
		.replace(/\bpi\/(?=[\d (])/g, "dpi/")
		.replace(/\bpi\/(\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?)/g, "dpi/$1")
		// A short user agent is the product's name, whether it is a nested value or inside a
		// recorded JSON string.
		.replace(/"User-Agent":(\s*)"pi"/g, '"User-Agent":$1"dpi"')
		.replace(/\\"User-Agent\\":\\"pi\\"/g, '\\"User-Agent\\":\\"dpi\\"')
		// Environment variables.
		.replace(/\bPI_(?=[A-Z_*])/g, "DPI_")
		// The port's own `pi_` names: generated tool-call ids, diagnostic type tags.
		.replace(/\bpi_([a-z])/g, "dpi_$1")
		// OAuth hints that name the client, in a query string or a form body, and the Codex
		// `originator`.
		.replace(/agent_name_hint=Pi\b/g, "agent_name_hint=dpi")
		.replace(/referrer=pi\b/g, "referrer=dpi")
		.replace(/originator=pi\b/g, "originator=dpi")
		// The program-status sequence a terminal reads: `]7501;state=…:app=pi`.
		.replace(/:app=pi\b/g, ":app=dpi")
		// The port's own `pi-` names: memory carrier keys, debug log, scratch directories. Wire ids
		// and third-party packages are held above, so they cannot match here.
		.replace(/\bpi-([a-z][a-z0-9-]*)/g, "dpi-$1")
		// The agent directory and the project config directory.
		.replace(/\.pi(?=[/"'\s\\])/g, ".dpi")
		.replace(/"\.pi"/g, '".dpi"')
		// Rust type names the fixture dispatches on.
		.replace(/\bPi(Messages|Decision|CodingAgent|Manifest|Config|Logo|RunDiagnostics)/g, "Dpi$1")
		// Telemetry span and metric names.
		.replace(/\bpi\.ai\./g, "dpi.ai.")
		// Bare values that are the product's name: the Codex `originator` header, the short user
		// agent, the program-status app name, the CLI command.
		.replace(
			/"(originator|expected|app|appName|command)":(\s*)"pi"/g,
			(_, key, space) => `"${key}":${space}"dpi"`,
		);
	return releaseEscapes(release(value));
}

/** The attribution constant: its name and URL travel together. */
function identity(text) {
	return text
		.replace(/"name":(\s*)"pi"/g, '"name":$1"dpi"')
		.replace(/"url":(\s*)"https:\/\/pi\.dev"/g, `"url":$1"${ATTRIBUTION_URL}"`);
}

/**
 * Fixtures whose recording is the product's own rendered text, so the standalone word is the name.
 * Everything else keeps `pi` where it is a corpus, a wire id or a generic function's input.
 */
export const WORD_SUITES = new Set();

/** Per-fixture profiles, keyed by fixture file name without `.json`. */
const PROFILES = {
	// The agent's records carry the default identity it sends.
	agent: ["identity"],
	// Help text, notices, session lines and install output are rendered by the product.
	coding_agent_cli_golden: ["words"],
	coding_agent_prompt: ["words"],
	// The changelog's links are the product's own repository.
	coding_agent_leaf: ["changelog", "words"],
	coding_agent_package_manager: ["words"],
	coding_agent_config: ["words"],
	coding_agent_cli_args: ["words"],
	coding_agent_system_prompt: ["words"],
	coding_agent_slash_commands: ["words"],
	coding_agent_theme: ["words"],
	coding_agent_events: ["words"],
	coding_agent_tool_search: ["words"],
	coding_agent_bash_execution: ["words"],
	coding_agent_builtin_tools: ["words"],
	coding_agent_js_extensions: ["words"],
	coding_agent_resource_loader: ["words"],
	coding_agent_runtime: ["identity", "words"],
	coding_agent_export_html: ["words"],
	coding_agent_extension_loader: ["words"],
};

/**
 * Substitutes brand tokens in one string of JSON text.
 *
 * @param {string} text
 * @param {string[]} [profile]
 * @returns {string}
 */
export function brandText(text, profile = []) {
	let out = structural(text);
	if (profile.includes("identity")) out = identity(out);
	if (profile.includes("changelog")) out = changelog(out);
	if (profile.includes("words")) out = words(out);
	return out;
}

/** The changelog's repository links: the port's own repository and its own layout. */
function changelog(text) {
	return text
		.replace(/https:\/\/github\.com\/earendil-works\/(?:pi|dpi)[a-z-]*/g, "https://github.com/jackoconner45/dpi")
		.replace(/\/blob\/(v[0-9.]+)\/packages\/coding-agent\//g, "/blob/$1/crates/dpi-coding-agent/")
		.replace(/\/tree\/(v[0-9.]+)\/packages\/coding-agent\//g, "/tree/$1/crates/dpi-coding-agent/")
		.replace(/\/blob\/(main|v[0-9.]+)\/packages\/coding-agent\//g, "/blob/$1/crates/dpi-coding-agent/");
}

/** Word-level rules for text the port renders itself. */
function words(text) {
	const { out: unescaped, release: releaseEscapes } = holdEscapes(text);
	// The third-party package names survived the structural pass; a whole-word rule would rename
	// their `pi-` prefix, so they are held here as well.
	const { out: held, release: releaseHeld } = hold(unescaped);
	const urls = [];
	// External hosts stay: `https://pi.dev/...`, `radius.pi.dev`, `pi.dev` itself.
	let out = held.replace(/(?:[a-z0-9-]+\.)*pi\.dev[^\s"\\]*/g, (url) => {
		urls.push(url);
		return `\u0001${urls.length - 1}\u0001`;
	});
	// The workspace checkout's own directory name (`rust-pi`) is a path, not a brand token. The word
	// rule below would see `pi` after the hyphen and rewrite the recorded path to `rust-dpi`.
	const checkouts = [];
	out = out.replace(/rust-pi(?=[/\\.\s"'`])/g, (name) => {
		checkouts.push(name);
		return `\u0007${checkouts.length - 1}\u0007`;
	});
	// A path segment `pi` is the original checkout, not the product's name.
	const paths = [];
	out = out.replace(/(?:~|\/)[A-Za-z0-9._-]*\/[Pp]i(?=\/)/g, (path) => {
		paths.push(path);
		return `\u0005${paths.length - 1}\u0005`;
	});
	// A Unicode property escape (`\p{Pi}` is "initial punctuation") is not the product's name.
	const properties = [];
	out = out.replace(/\\[pP]\{[A-Za-z_]+\}/g, (property) => {
		properties.push(property);
		return `\u0006${properties.length - 1}\u0006`;
	});
	const latex = [];
	out = out.replace(/\\(?:pi|Pi)\b/g, (command) => {
		latex.push(command);
		return `\u0002${latex.length - 1}\u0002`;
	});
	out = out.replace(/\bpi\b/g, "dpi").replace(/\bPi\b/g, "dpi");
	out = out.replace(/\u0002(\d+)\u0002/g, (_, index) => latex[Number(index)]);
	out = out.replace(/\u0005(\d+)\u0005/g, (_, index) => paths[Number(index)]);
	out = out.replace(/\u0006(\d+)\u0006/g, (_, index) => properties[Number(index)]);
	out = out.replace(/\u0007(\d+)\u0007/g, (_, index) => checkouts[Number(index)]);
	out = out.replace(/\u0001(\d+)\u0001/g, (_, index) => urls[Number(index)]);
	return releaseEscapes(releaseHeld(out));
}

/**
 * Substitutes brand tokens throughout a recorded value, leaving its shape and key order alone.
 *
 * @param {unknown} value
 * @param {string[]} [profile]
 * @returns {unknown}
 */
export function brandValue(value, profile = []) {
	return JSON.parse(brandText(JSON.stringify(value, null, "\t"), profile));
}

/**
 * The profile for a fixture, from its file name without the extension.
 *
 * @param {string} suite
 * @returns {string[]}
 */
export function profileFor(suite) {
	return PROFILES[suite] ?? (WORD_SUITES.has(suite) ? ["words"] : []);
}

if (process.argv[1] && process.argv[1].endsWith("brand.mjs") && process.argv[2] === "--check") {
	let failed = false;
	for (const path of process.argv.slice(3)) {
		const suite = path.replace(/.*\//, "").replace(/\.json$/, "");
		const before = readFileSync(path, "utf8");
		if (before !== brandText(before, profileFor(suite))) {
			console.error(`not substituted: ${path}`);
			failed = true;
		}
	}
	process.exit(failed ? 1 : 0);
}
