// The coding agent's keybindings: the platform-dependent table, the schema rule, the legacy-name
// migration, and what a `keybindings.json` file resolves to.
//
// `KEYBINDINGS` and `APP_KEYBINDINGS` are module-level constants baked from `process.platform` and
// `useWindowsKeybindings()`, so each host variant is a separate module instance: the suite sets the
// platform and the WSL variables, then imports the module with a distinct query string.
//
//   node tools/gen-golden.mjs coding_agent_keybindings crates/dpi-coding-agent/tests/fixtures/coding_agent_keybindings.json

import { registerHooks } from "node:module";
import { existsSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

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
		if (specifier.endsWith(".json") && specifier.includes("/data/")) {
			return { url: `file://${emptyJsonPath()}`, shortCircuit: true };
		}
		return nextResolve(specifier, context);
	},
});

const KEYBINDINGS_PATH = `${ROOT}/packages/coding-agent/src/core/keybindings.ts`;
const KEY_ID_SCHEMA_PATH = `${ROOT}/packages/coding-agent/src/core/key-id-schema.ts`;
const KEYS_PATH = `${ROOT}/packages/tui/src/keys.ts`;

const { Compile } = await import(`${ROOT}/node_modules/typebox/build/compile/index.mjs`);
const keyIdSchema = await import(KEY_ID_SCHEMA_PATH);
const validateValue = Compile(keyIdSchema.KeybindingValueSchema);
const keys = await import(KEYS_PATH);

const WSL_KEYS = ["WSL_DISTRO_NAME", "WSL_INTEROP"];

/** Set the platform and the WSL variables for the duration of `run`. */
async function withHost(platform, env, run) {
	const originalPlatform = process.platform;
	const originalEnv = Object.fromEntries(WSL_KEYS.map((key) => [key, process.env[key]]));
	try {
		Object.defineProperty(process, "platform", { value: platform, configurable: true });
		for (const key of WSL_KEYS) {
			const value = env[key];
			if (value === undefined) delete process.env[key];
			else process.env[key] = value;
		}
		return await run();
	} finally {
		Object.defineProperty(process, "platform", { value: originalPlatform, configurable: true });
		for (const key of WSL_KEYS) {
			const value = originalEnv[key];
			if (value === undefined) delete process.env[key];
			else process.env[key] = value;
		}
	}
}

const hosts = [
	{ name: "linux", platform: "linux", env: {} },
	{ name: "linux wsl name", platform: "linux", env: { WSL_DISTRO_NAME: "Ubuntu" } },
	{ name: "linux wsl interop", platform: "linux", env: { WSL_INTEROP: "/run/WSL/1_interop" } },
	{ name: "linux wsl empty name", platform: "linux", env: { WSL_DISTRO_NAME: "" } },
	{ name: "win32", platform: "win32", env: {} },
	{ name: "darwin", platform: "darwin", env: {} },
	{ name: "freebsd", platform: "freebsd", env: {} },
];

const tables = [];
for (const host of hosts) {
	tables.push(
		await withHost(host.platform, host.env, async () => {
			const module = await import(`${KEYBINDINGS_PATH}?host=${encodeURIComponent(host.name)}`);
			return {
				name: host.name,
				platform: host.platform,
				env: host.env,
				windowsKeybindings: module.useWindowsKeybindings(),
				entries: Object.entries(module.KEYBINDINGS).map(([id, definition]) => [
					id,
					Array.isArray(definition.defaultKeys) ? definition.defaultKeys : [definition.defaultKeys],
					definition.description ?? null,
				]),
			};
		}),
	);
}

// The module instance every file case uses: the host this machine is, which must not be WSL, so the
// fixture and the Rust test agree on one table. The Rust test passes an empty environment.
const clean = await withHost(
	process.platform,
	{},
	async () => {
		const module = await import(`${KEYBINDINGS_PATH}?host=files`);
		return { module, windowsKeybindings: module.useWindowsKeybindings() };
	},
);
if (clean.windowsKeybindings) {
	throw new Error("the keybindings file cases must be recorded on a non-WSL host");
}
const KEYBINDINGS = clean.module;

const baseKeys = Object.values(keys.Key).filter((value) => typeof value === "string");

const keyIdCorpus = [
	...baseKeys,
	...baseKeys.map((key) => `ctrl+${key}`),
	...baseKeys.map((key) => `shift+alt+${key}`),
	"a",
	"z",
	"9",
	"0",
	"A",
	"Z",
	"aa",
	"pageup",
	"pageUp",
	"PageUp",
	"escape",
	"Escape",
	"ctrl++",
	"ctrl+-",
	"ctrl+ctrl+c",
	"shift+shift+a",
	"alt+alt+alt+a",
	"super+super+a",
	"ctrl+shift+alt+super+p",
	"ctrl+shift+alt+super+ctrl+p",
	"ctrl+",
	"ctrl",
	"+",
	"-",
	"",
	" ",
	"ctrl+ ",
	" ctrl+a",
	"ctrl+a ",
	"ctrl+shift+ctrl+a",
	"meta+a",
	"ctrl+ü",
	"ctrl+\nctrl+a",
];

const keyIdCases = keyIdCorpus.map((value) => ({ value, valid: validateValue.Check(value) }));

const valueCases = [
	...keyIdCorpus.map((value) => ({ name: value, value, valid: validateValue.Check(value) })),
	{ name: "empty list", value: [], valid: validateValue.Check([]) },
	{ name: "one valid", value: ["ctrl+a"], valid: validateValue.Check(["ctrl+a"]) },
	{ name: "two valid", value: ["ctrl+a", "escape"], valid: validateValue.Check(["ctrl+a", "escape"]) },
	{ name: "one invalid", value: ["ctrl+a", "bad key"], valid: validateValue.Check(["ctrl+a", "bad key"]) },
	{ name: "non-string item", value: [1], valid: validateValue.Check([1]) },
	{ name: "number", value: 5, valid: validateValue.Check(5) },
	{ name: "null", value: null, valid: validateValue.Check(null) },
	{ name: "object", value: {}, valid: validateValue.Check({}) },
];

const legacyNames = [
	"cursorUp",
	"cursorDown",
	"cursorLeft",
	"cursorRight",
	"cursorWordLeft",
	"cursorWordRight",
	"cursorLineStart",
	"cursorLineEnd",
	"jumpForward",
	"jumpBackward",
	"pageUp",
	"pageDown",
	"deleteCharBackward",
	"deleteCharForward",
	"deleteWordBackward",
	"deleteWordForward",
	"deleteToLineStart",
	"deleteToLineEnd",
	"yank",
	"yankPop",
	"undo",
	"newLine",
	"submit",
	"tab",
	"copy",
	"selectUp",
	"selectDown",
	"selectPageUp",
	"selectPageDown",
	"selectConfirm",
	"selectCancel",
	"interrupt",
	"clear",
	"exit",
	"suspend",
	"cycleThinkingLevel",
	"cycleModelForward",
	"cycleModelBackward",
	"selectModel",
	"expandTools",
	"toggleThinking",
	"toggleSessionNamedFilter",
	"externalEditor",
	"followUp",
	"dequeue",
	"pasteImage",
	"newSession",
	"tree",
	"fork",
	"resume",
	"treeFoldOrUp",
	"treeUnfoldOrDown",
	"treeEditLabel",
	"treeToggleLabelTimestamp",
	"toggleSessionPath",
	"toggleSessionSort",
	"renameSession",
	"deleteSession",
	"deleteSessionNoninvasive",
];

const rawConfigs = [
	{ name: "empty", raw: {} },
	{ name: "one legacy", raw: { undo: "ctrl+u" } },
	{ name: "every legacy name", raw: Object.fromEntries(legacyNames.map((name) => [name, "ctrl+a"])) },
	{ name: "legacy and current", raw: { undo: "ctrl+u", "tui.editor.undo": "ctrl+z" } },
	{ name: "current only", raw: { "tui.editor.undo": "ctrl+z" } },
	{ name: "unknown extra", raw: { "zzz.custom": "alt+z", "app.interrupt": "ctrl+k" } },
	{ name: "extras sorted", raw: { beta: "alt+b", alpha: "alt+a", gamma: "alt+g" } },
	{ name: "integer-like keys", raw: Object.fromEntries([["2", "alt+c"], ["1", "alt+b"], ["x", "alt+x"]]) },
	{ name: "duplicate legacy entries", raw: { undo: "ctrl+u", yank: "ctrl+y" } },
	{ name: "invalid value kept", raw: { "tui.editor.undo": "bad key", "app.clear": "ctrl+c" } },
	{ name: "non-string values", raw: { "app.clear": 5, "app.exit": true, "app.interrupt": null } },
	{ name: "schema member", raw: { $schema: "https://pi.dev/keybindings.json", "app.clear": "ctrl+c" } },
];

const migrated = rawConfigs.map(({ name, raw }) => {
	const result = KEYBINDINGS.migrateKeybindingsConfig(raw);
	return {
		name,
		raw: Object.entries(raw),
		config: Object.entries(result.config),
		migrated: result.migrated,
	};
});

const fileTexts = [
	{ name: "absent", text: null },
	{ name: "empty object", text: "{}" },
	{ name: "schema only", text: '{"$schema":"https://pi.dev/keybindings.json"}' },
	{ name: "single key", text: '{"tui.editor.cursorUp":"ctrl+k"}' },
	{ name: "list of keys", text: '{"tui.editor.cursorUp":["ctrl+k","alt+k"]}' },
	{ name: "unbind", text: '{"tui.editor.cursorUp":[]}' },
	{ name: "invalid value", text: '{"tui.editor.cursorUp":"bad key"}' },
	{ name: "repeated modifier", text: '{"tui.editor.cursorUp":"ctrl+ctrl+k"}' },
	{ name: "unknown binding", text: '{"unknown.binding":"ctrl+k"}' },
	{ name: "legacy name", text: '{"undo":"ctrl+u"}' },
	{ name: "legacy and current", text: '{"undo":"ctrl+u","tui.editor.undo":"ctrl+z"}' },
	{ name: "not json", text: "{oops" },
	{ name: "json array", text: '["ctrl+a"]' },
	{ name: "json number", text: "42" },
	{ name: "json null", text: "null" },
	{ name: "bom", text: '\uFEFF{"app.clear":"ctrl+k"}' },
	{ name: "empty file", text: "" },
	{ name: "conflict", text: '{"app.clear":"ctrl+k","app.exit":"ctrl+k"}' },
	{ name: "app keys", text: '{"app.clear":"ctrl+k","app.suspend":"alt+s"}' },
];

const files = fileTexts.map(({ name, text }) => {
	const dir = mkdtempSync(join(tmpdir(), "pi-keybindings-"));
	if (text !== null) writeFileSync(join(dir, "keybindings.json"), text);
	const manager = KEYBINDINGS.KeybindingsManager.create(dir);
	const user = manager.getUserBindings();
	manager.reload();
	const reloaded = manager.getUserBindings();
	return {
		name,
		text,
		user: Object.entries(user).map(([id, value]) => [id, value]),
		reloaded: Object.entries(reloaded).map(([id, value]) => [id, value]),
		effective: manager.getEffectiveConfig(),
		conflicts: manager.getConflicts().map((conflict) => [conflict.key, conflict.keybindings]),
	};
});

export async function generate() {
	return {
		keyId: {
			baseKeys,
			cases: keyIdCases,
			values: valueCases,
		},
		hosts: tables,
		migrations: migrated,
		files,
	};
}
