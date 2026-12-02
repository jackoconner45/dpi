// Golden values for the interactive bash execution component.
//
// `bash-execution.ts` renders a running command's streamed output between two borders and then its
// exit status. This suite drives the real component through the states a `!command` reaches and
// records every frame it produces, so the port is compared on bytes rather than on a reading of the
// source. The states are:
//
//   * `running` — mounted, no output yet: the header and the loader's own spacer and spinner line.
//   * `streamed` — chunks that do not align to lines, including a partial final line, CR progress
//     output and an ANSI-coloured chunk, while the command is still running.
//   * `success` — exit 0: the loader is gone and no status line is added.
//   * `error` — exit 3: `(exit 3)` in the error colour.
//   * `cancelled` — an interrupted command: `(cancelled)` in the warning colour, and no exit code.
//   * `excluded` — `!!`: the same frames with the border and header in `dim` rather than `bashMode`.
//   * `collapsed` / `expanded` — 25 lines against the 20-line preview, with the hidden-line hint
//     that each state shows.
//   * `truncated_lines` / `truncated_bytes` — over the context limits, so the context truncation's
//     own note appears after the hidden-line count.
//
// The loader is stopped after each render: the original owns a `setInterval`, and leaving one live
// per case would keep the process alive. Its frame is recorded at frame 0, which is deterministic.
//
// Usage: node tools/gen-golden.mjs coding_agent_bash_execution crates/dpi-coding-agent/tests/fixtures/coding_agent_bash_execution.json

import { registerHooks } from "node:module";

import { registerBrandedAppConstants } from "./brand-harness.mjs";
import { existsSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

// `theme.bold` is `chalk.bold`, and chalk emits no escape sequence when stdout is not a colour
// terminal. The frames must carry the bold sequence the port emits, so the level is forced before
// `theme.ts` (and therefore chalk) is imported.
process.env.FORCE_COLOR = "3";

const ROOT = "/home/malachi/pi";

const PACKAGES = {
	"@earendil-works/pi-ai": `${ROOT}/packages/ai/src`,
	"@earendil-works/pi-agent-core": `${ROOT}/packages/agent/src`,
	"@earendil-works/pi-schema": `${ROOT}/packages/schema/src`,
	"@earendil-works/pi-mcp": `${ROOT}/packages/mcp/src`,
	"@earendil-works/pi-telemetry": `${ROOT}/packages/telemetry/src`,
	"@earendil-works/pi-tui": `${ROOT}/packages/tui/src`,
	"@earendil-works/pi-codemode": `${ROOT}/packages/codemode/src`,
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
		if (specifier === "typebox/compile") {
			return { url: `file://${ROOT}/node_modules/typebox/build/compile/index.mjs`, shortCircuit: true };
		}
		if (specifier.endsWith(".json") && specifier.includes("/data/")) {
			return { url: `file://${emptyJsonPath()}`, shortCircuit: true };
		}
		return nextResolve(specifier, context);
	},
});

// The frame is rendered by the original, and its padding comes from the app name.
registerBrandedAppConstants();
const CODING_AGENT = `${ROOT}/packages/coding-agent/src`;
const COMPONENT_PATH = `${CODING_AGENT}/modes/interactive/components/bash-execution.ts`;

// The component renders through the singleton theme and reads its key hints from the global
// keybindings, exactly as the application initializes both at startup.
const { setCapabilityOverrides } = await import(`${ROOT}/packages/tui/src/terminal-image.ts`);
setCapabilityOverrides({ trueColor: true });
const { initTheme } = await import(`${CODING_AGENT}/modes/interactive/theme/theme.ts`);
initTheme("dark");
const { KeybindingsManager } = await import(`${CODING_AGENT}/core/keybindings.ts`);
const { setKeybindings } = await import(`${ROOT}/packages/tui/src/keybindings.ts`);
setKeybindings(KeybindingsManager.create(mkdtempSync(join(tmpdir(), "pi-keybindings-"))));

const { BashExecutionComponent } = await import(COMPONENT_PATH);
const { DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES } = await import(
	`${CODING_AGENT}/core/tools/truncate.ts`
);

const ui = { requestRender() {} };

/** One recorded case: its input, the frames it produced and the raw output it held. */
function record(name, options) {
	const {
		command,
		excludeFromContext = false,
		outputPad = 1,
		width = 40,
		chunks = [],
		recipe,
		expanded,
		complete,
	} = options;

	const input = recipe ? recipeChunks(recipe) : chunks;
	const component = new BashExecutionComponent(command, ui, excludeFromContext, outputPad);
	const frames = {};
	const render = (stage) => {
		frames[stage] = component.render(width);
		// The original's loader owns a `setInterval`; stop it so the process can exit.
		component.loader.stop();
	};

	if (expanded !== undefined) {
		component.setExpanded(expanded);
	}
	if (input.length === 0 && !complete) {
		render("initial");
	}
	for (const chunk of input) {
		component.appendOutput(chunk);
	}
	if (input.length > 0 && !complete) {
		render("streamed");
	}
	if (complete) {
		component.setComplete(
			complete.exitCode,
			complete.cancelled ?? false,
			complete.truncation,
			complete.fullOutputPath,
			complete.fullOutputError,
		);
		render(expanded ? "expanded" : "complete");
	}
	return {
		name,
		command,
		exclude_from_context: excludeFromContext,
		output_pad: outputPad,
		width,
		expanded: expanded ?? false,
		complete: complete ?? null,
		// A corpus too large to write out twice is a recipe the test expands the same way; a small
		// one is recorded literally.
		...(recipe ? { recipe } : { chunks, output: component.getOutput() }),
		frames,
	};
}

/** The chunks a recipe expands to, shared with the Rust test's `recipe_chunks`. */
function recipeChunks(recipe) {
	switch (recipe.kind) {
		case "numbered_lines":
			return [numberedLines(recipe.count, recipe.prefix)];
		case "repeat":
			return [`${recipe.character.repeat(recipe.count)}\n`];
		default:
			throw new Error(`unknown recipe ${recipe.kind}`);
	}
}

/** A command's output as `count` numbered lines. */
function numberedLines(count, prefix = "line") {
	return Array.from({ length: count }, (_, index) => `${prefix} ${index}`).join("\n");
}

export async function generate() {
	const cases = [];

	cases.push(
		record("running", { command: "echo hi", chunks: [] }),
		record("streamed", {
			command: "printf 'a\\r\\nb'",
			chunks: ["par", "tial line\nsecond ", "line\n\x1b[31mred\x1b[39m\n", "10%\r20%"],
		}),
		record("success", {
			command: "echo done",
			chunks: ["done\n"],
			complete: { exitCode: 0 },
		}),
		record("error", {
			command: "false",
			chunks: ["boom\n"],
			complete: { exitCode: 3 },
		}),
		record("cancelled", {
			command: "sleep 90",
			chunks: ["starting\n"],
			complete: { exitCode: 130, cancelled: true },
		}),
		record("excluded", {
			command: "echo secret",
			excludeFromContext: true,
			chunks: ["secret\n"],
			complete: { exitCode: 0 },
		}),
		record("collapsed", {
			command: "seq 25",
			chunks: [numberedLines(25)],
			complete: { exitCode: 0 },
			expanded: false,
			width: 60,
		}),
		record("expanded", {
			command: "seq 25",
			chunks: [numberedLines(25)],
			complete: { exitCode: 0 },
			expanded: true,
			width: 60,
		}),
		record("truncated_lines", {
			command: "seq many",
			recipe: { kind: "numbered_lines", count: DEFAULT_MAX_LINES + 10, prefix: "out" },
			complete: { exitCode: 0 },
			expanded: false,
			width: 60,
		}),
		record("truncated_bytes", {
			command: "head -c big",
			recipe: { kind: "repeat", character: "x", count: DEFAULT_MAX_BYTES + 100 },
			complete: { exitCode: 0 },
			expanded: false,
			width: 60,
		}),
		record("reported_truncation", {
			command: "tool truncated",
			chunks: ["one\ntwo\n"],
			complete: {
				exitCode: 0,
				truncation: { truncated: true, content: "two\n" },
				fullOutputPath: "/tmp/agent-bash-123.log",
			},
		}),
		record("missing_full_output", {
			command: "tool truncated",
			chunks: ["one\n"],
			complete: {
				exitCode: 0,
				truncation: { truncated: true, content: "one\n" },
				fullOutputError: "EACCES: permission denied",
			},
		}),
	);

	return { limits: { maxLines: DEFAULT_MAX_LINES, maxBytes: DEFAULT_MAX_BYTES }, cases };
}
