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
	ai_mistral: () => import("./suites/ai_mistral.mjs"),
	ai_openai_completions: () => import("./suites/ai_openai_completions.mjs"),
};

const name = process.argv[2];
if (!name || !SUITES[name]) {
	console.error(`usage: node tools/gen-golden.mjs <${Object.keys(SUITES).join("|")}>`);
	process.exit(1);
}

const suite = await SUITES[name]();
const result = await suite.generate();
writeFileSync(process.argv[3] ?? `/dev/stdout`, JSON.stringify(result, null, "\t"));
console.error(`${name}: ${JSON.stringify(result).length} bytes`);
