// Extracts golden values from the original TypeScript library.
//
// This is the oracle: it loads packages/tui/src directly (Node 26 strips types), so every
// expectation it writes comes from the implementation being ported rather than from a reading of
// it. The Rust tests assert against the JSON it produces.
//
// Usage: node tools/gen-golden.mjs <suite> > fixtures/<suite>.json

import { writeFileSync } from "node:fs";

const SUITES = {
	width: () => import("./suites/width.mjs"),
	autocomplete: () => import("./suites/autocomplete.mjs"),
	transform: () => import("./suites/transform.mjs"),
	fuzzy: () => import("./suites/fuzzy.mjs"),
	latex: () => import("./suites/latex.mjs"),
	keys: () => import("./suites/keys.mjs"),
	colors: () => import("./suites/colors.mjs"),
	components: () => import("./suites/components.mjs"),
	editor: () => import("./suites/editor.mjs"),
	markdown: () => import("./suites/markdown.mjs"),
	markdown_render: () => import("./suites/markdown_render.mjs"),
	alt_screen_search: () => import("./suites/alt_screen_search.mjs"),
	wheel_scroll: () => import("./suites/wheel_scroll.mjs"),
	render: () => import("./suites/render.mjs"),
	terminal_image: () => import("./suites/terminal_image.mjs"),
	mcp: () => import("./suites/mcp.mjs"),
	telemetry: () => import("./suites/telemetry.mjs"),
	ai_types: () => import("./suites/ai_types.mjs"),
	ai_utils: () => import("./suites/ai_utils.mjs"),
	codemode: () => import("./suites/codemode.mjs"),
	agent: () => import("./suites/agent.mjs"),
	streaming_json: () => import("./suites/streaming_json.mjs"),
	ai_pi_messages: () => import("./suites/ai_pi_messages.mjs"),
	ai_google_generative_ai: () => import("./suites/ai_google_generative_ai.mjs"),
	ai_google_vertex: () => import("./suites/ai_google_vertex.mjs"),
	ai_mistral: () => import("./suites/ai_mistral.mjs"),
	ai_openai_completions: () => import("./suites/ai_openai_completions.mjs"),
	ai_openai_responses: () => import("./suites/ai_openai_responses.mjs"),
	ai_anthropic: () => import("./suites/ai_anthropic.mjs"),
	chord_foundation: () => import("./suites/chord_foundation.mjs"),
	chord_tracker: () => import("./suites/chord_tracker.mjs"),
	chord_documents: () => import("./suites/chord_documents.mjs"),
	coding_agent_mcp: () => import("./suites/coding_agent_mcp.mjs"),
	coding_agent_messages: () => import("./suites/coding_agent_messages.mjs"),
	coding_agent_leaf: () => import("./suites/coding_agent_leaf.mjs"),
	coding_agent_tools: () => import("./suites/coding_agent_tools.mjs"),
	coding_agent_config: () => import("./suites/coding_agent_config.mjs"),
};

/**
 * Suites that must run with `--conditions=source`.
 *
 * A workspace package that ships TypeScript only in this checkout has no `dist/`, so a plain `import`
 * resolves to a missing `index.js`. Run these as `node --conditions=source tools/gen-golden.mjs <suite>`;
 * the registry cannot set conditions for its own process, so it re-executes itself with them.
 */
const SOURCE_CONDITIONS = new Set(["chord_foundation", "chord_tracker", "chord_documents"]);

const name = process.argv[2];
if (!name || !SUITES[name]) {
	console.error(`usage: node tools/gen-golden.mjs <${Object.keys(SUITES).join("|")}>`);
	process.exit(1);
}

if (SOURCE_CONDITIONS.has(name) && !process.execArgv.some((arg) => arg.includes("source"))) {
	const { spawnSync } = await import("node:child_process");
	const result = spawnSync(
		process.execPath,
		["--conditions=source", ...process.execArgv, process.argv[1], ...process.argv.slice(2)],
		{ stdio: "inherit" },
	);
	process.exit(result.status ?? 1);
}

const suite = await SUITES[name]();
const result = await suite.generate();
writeFileSync(process.argv[3] ?? `/dev/stdout`, JSON.stringify(result, null, "\t"));
console.error(`${name}: ${JSON.stringify(result).length} bytes`);
