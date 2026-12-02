// Golden values for the coding agent's composition chain: `core/sdk.ts`,
// `core/agent-session-services.ts`, `core/model-resolver.ts`'s `findInitialModel`, and the tool-list
// rules in `core/settings-manager.ts`.
//
// These four decide what a session starts as - which model it talks to, at which thinking level, with
// which tools, and which metadata it records - and every one of those is a pure decision once the
// services exist. So the suite drives the real `createAgentSession` with a synthetic provider and an
// in-memory session, and records the decision rather than the machinery:
//
//   1. **`findInitialModel`** over five inputs: nothing configured, a saved default, a saved default with a
//      global level, a per-model level, and a resume. The resume case is `isContinuing`, which skips the
//      scoped-model branch.
//   2. **`createAgentSession`'s decisions**: model, thinking level, active tool names, the branch entries
//      it appended, and the fallback message. Nine option shapes plus three resumes and the no-model case,
//      because the tool rules are dense and the no-model message is long.
//   3. **Services construction**: the resolved cwd/agentDir, the member list, and the diagnostic text for a
//      valid and a malformed `models.json`. The malformed case records the message's two halves (the
//      runtime's error and the file path), which is what a port has to reproduce.
//   4. **The tool-list rules**, over a corpus: `isToolModifier`, `getToolListError` and
//      `applyToolModifiers`, including the order-sensitive pairs and the `+`-alone case.
//
// Nothing here is a rendering, and nothing calls a provider: the synthetic provider's base URL is
// `https://api.synth.invalid`, which never resolves.
//
// Usage: node tools/gen-golden.mjs coding_agent_runtime_chain \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_runtime_chain.json

import { existsSync, mkdirSync, mkdtempSync, writeFileSync } from "node:fs";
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
};

/** A source checkout has no `dist/`, so workspace packages resolve to their source entry points. */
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

/** The provider catalogues under `data/` are gitignored, so they are served an empty document. */
let emptyJsonPath;
function emptyJson() {
	if (!emptyJsonPath) {
		const dir = mkdtempSync(join(tmpdir(), "pi-empty-json-"));
		emptyJsonPath = join(dir, "empty.json");
		writeFileSync(emptyJsonPath, "{}");
	}
	return emptyJsonPath;
}

registerHooks({
	resolve(specifier, context, nextResolve) {
		const found = resolveSource(specifier);
		if (found) return { url: `file://${found}`, shortCircuit: true };
		if (specifier.endsWith(".json") && specifier.includes("/data/")) {
			return { url: `file://${emptyJson()}`, shortCircuit: true };
		}
		return nextResolve(specifier, context);
	},
});

const SYNTH = "synth";
const SYNTH_MODELS = [
	{
		id: "alpha",
		name: "Alpha",
		reasoning: true,
		thinkingLevels: ["low", "medium", "high"],
		input: ["text"],
		output: ["text"],
		contextWindow: 200000,
		maxTokens: 8192,
		cost: { input: 1, output: 2 },
	},
	{
		id: "beta",
		name: "Beta",
		reasoning: false,
		input: ["text"],
		output: ["text"],
		contextWindow: 100000,
		maxTokens: 4096,
		cost: { input: 1, output: 1 },
	},
];

/** A temp agent directory with the given `auth.json` and `models.json` text. */
function agentDirWith({ auth = {}, models = {} } = {}) {
	const root = mkdtempSync(join(tmpdir(), "pi-chain-"));
	const agentDir = join(root, "agent");
	mkdirSync(agentDir, { recursive: true });
	writeFileSync(join(agentDir, "auth.json"), JSON.stringify(auth));
	writeFileSync(
		join(agentDir, "models.json"),
		typeof models === "string" ? models : JSON.stringify(models),
	);
	const cwd = join(root, "project");
	mkdirSync(cwd, { recursive: true });
	return { root, agentDir, cwd };
}

export async function generate() {
	const { createAgentSession } = await import(
		`${REPOSITORY_ROOT}/packages/coding-agent/src/core/sdk.ts`
	);
	const { createAgentSessionServices } = await import(
		`${REPOSITORY_ROOT}/packages/coding-agent/src/core/agent-session-services.ts`
	);
	const { findInitialModel } = await import(
		`${REPOSITORY_ROOT}/packages/coding-agent/src/core/model-resolver.ts`
	);
	const { applyToolModifiers, getToolListError, isToolModifier } = await import(
		`${REPOSITORY_ROOT}/packages/coding-agent/src/core/settings-manager.ts`
	);
	const { SessionManager } = await import(
		`${REPOSITORY_ROOT}/packages/coding-agent/src/core/session-manager.ts`
	);
	const { SettingsManager } = await import(
		`${REPOSITORY_ROOT}/packages/coding-agent/src/core/settings-manager.ts`
	);
	const { ModelRuntime } = await import(
		`${REPOSITORY_ROOT}/packages/coding-agent/src/core/model-runtime.ts`
	);
	const { SessionImportFileNotFoundError } = await import(
		`${REPOSITORY_ROOT}/packages/coding-agent/src/core/agent-session-runtime.ts`
	);

	const { agentDir, cwd } = agentDirWith({
		auth: { [SYNTH]: { type: "api_key", key: "synthetic-key" } },
	});
	process.env.PI_CODING_AGENT_DIR = agentDir;

	/** A runtime with the synthetic provider registered, and no builtin models. */
	const synthRuntime = async () => {
		const runtime = await ModelRuntime.create({});
		runtime.registerProvider(SYNTH, {
			name: "Synth",
			api: "anthropic-messages",
			baseUrl: "https://api.synth.invalid",
			models: SYNTH_MODELS,
		});
		return runtime;
	};

	// 1. findInitialModel.
	const runtime = await synthRuntime();
	const findInputs = [
		{ label: "nothing configured", options: {} },
		{ label: "saved default", options: { defaultProvider: SYNTH, defaultModelId: "beta" } },
		{
			label: "saved default with global level",
			options: { defaultProvider: SYNTH, defaultModelId: "beta", defaultThinkingLevel: "high" },
		},
		{
			label: "per-model level beats global",
			options: {
				defaultProvider: SYNTH,
				defaultModelId: "beta",
				defaultThinkingLevel: "high",
				modelThinkingLevels: { "synth/beta": "low" },
			},
		},
		{
			label: "resume skips the scoped branch",
			options: {
				isContinuing: true,
				scopedModels: [{ model: runtime.getModel(SYNTH, "alpha") }],
				defaultProvider: SYNTH,
				defaultModelId: "beta",
			},
		},
	];
	const findInitialModelCases = [];
	for (const { label, options } of findInputs) {
		const result = await findInitialModel({
			scopedModels: [],
			isContinuing: false,
			modelRuntime: runtime,
			...options,
		});
		findInitialModelCases.push({
			label,
			input: {
				isContinuing: options.isContinuing ?? false,
				has_scoped_models: (options.scopedModels ?? []).length > 0,
				default_provider: options.defaultProvider ?? null,
				default_model_id: options.defaultModelId ?? null,
				default_thinking_level: options.defaultThinkingLevel ?? null,
				model_thinking_levels: options.modelThinkingLevels ?? {},
			},
			model: result.model ? `${result.model.provider}/${result.model.id}` : null,
			thinking_level: result.thinkingLevel,
		});
	}

	// 2. createAgentSession decisions.
	const branchOf = (manager) =>
		manager.getBranch().map((entry) => {
			if (entry.type === "model_change") return `model_change:${entry.provider}/${entry.modelId}`;
			if (entry.type === "thinking_level_change") return `thinking_level:${entry.thinkingLevel}`;
			return entry.type;
		});

	const sessionCase = async (label, buildOptions) => {
		const manager = SessionManager.inMemory(cwd);
		const settings = SettingsManager.create(cwd, agentDir);
		const options = await buildOptions(manager, settings);
		try {
			const result = await createAgentSession({
				cwd,
				agentDir,
				sessionManager: manager,
				settingsManager: settings,
				...options,
			});
			return {
				label,
				model: result.session.model ? `${result.session.model.provider}/${result.session.model.id}` : null,
				thinking_level: result.session.thinkingLevel,
				tools: result.session.getActiveToolNames(),
				fallback: result.modelFallbackMessage ?? null,
				branch: branchOf(manager),
			};
		} catch (error) {
			return { label, error: error.message };
		}
	};

	const sessionCases = [];
	/** Each shape returns the options it adds; `runtime` is the synthetic one unless a shape replaces it. */
	const shapes = [
		["default", () => ({})],
		["tools allowlist", () => ({ tools: ["read", "grep"] })],
		["tools modifiers amend the defaults", () => ({ tools: ["+grep", "-bash"] })],
		["noTools all", () => ({ noTools: "all" })],
		["noTools builtin", () => ({ noTools: "builtin" })],
		[
			"excludeTools after tools",
			() => ({ tools: ["read", "grep", "bash"], excludeTools: ["grep"] }),
		],
		["mixed tool list", () => ({ tools: ["read", "+grep"] })],
		["explicit thinking level", () => ({ thinkingLevel: "high" })],
		["explicit model clamps the level", (runtime) => ({ model: runtime.getModel(SYNTH, "beta"), thinkingLevel: "high" })],
	];
	for (const [label, build] of shapes) {
		sessionCases.push(
			await sessionCase(label, async () => {
				const runtime = await synthRuntime();
				return { modelRuntime: runtime, ...build(runtime) };
			}),
		);
	}

	// Resumes: an existing transcript with and without a recorded thinking level.
	const resumeCase = async (label, { levelEntry, auth }) => {
		if (!auth) writeFileSync(join(agentDir, "auth.json"), JSON.stringify({}));
		const manager = SessionManager.inMemory(cwd);
		manager.appendModelChange(SYNTH, "beta");
		if (levelEntry) manager.appendThinkingLevelChange("high");
		manager.appendMessage({ role: "user", content: "hello", timestamp: 1 });
		const runtime = await synthRuntime();
		const settings = SettingsManager.create(cwd, agentDir);
		const result = await createAgentSession({
			cwd,
			agentDir,
			modelRuntime: runtime,
			sessionManager: manager,
			settingsManager: settings,
		});
		if (!auth) {
			writeFileSync(
				join(agentDir, "auth.json"),
				JSON.stringify({ [SYNTH]: { type: "api_key", key: "synthetic-key" } }),
			);
		}
		return {
			label,
			model: result.session.model ? `${result.session.model.provider}/${result.session.model.id}` : null,
			thinking_level: result.session.thinkingLevel,
			tools: result.session.getActiveToolNames(),
			fallback: result.modelFallbackMessage ?? null,
			branch: branchOf(manager),
		};
	};
	sessionCases.push(await resumeCase("resume with a recorded level", { levelEntry: true, auth: true }));
	sessionCases.push(
		await resumeCase("resume without a recorded level", { levelEntry: false, auth: true }),
	);
	sessionCases.push(await resumeCase("resume with no credentials", { levelEntry: true, auth: false }));

	// No model available: the message names both docs files, which is the string a port must reproduce.
	const emptyRuntime = await ModelRuntime.create({});
	sessionCases.push(
		await sessionCase("no models available", async () => ({ modelRuntime: emptyRuntime })),
	);

	// 3. Services construction.
	const servicesValid = await createAgentSessionServices({
		cwd,
		agentDir,
		settingsManager: SettingsManager.create(cwd, agentDir),
	});
	const brokenDir = agentDirWith({ models: "{ not json" });
	const servicesBroken = await createAgentSessionServices({
		cwd,
		agentDir: brokenDir.agentDir,
		settingsManager: SettingsManager.create(cwd, brokenDir.agentDir),
	});

	// 4. The tool-list rules.
	const toolCorpus = [
		[],
		["read"],
		["read", "grep"],
		["read", "+grep"],
		["+grep"],
		["+grep", "-bash"],
		["+re*"],
		["*"],
		["+"],
		["-"],
	];
	// The base `applyToolModifiers` is exercised against, recorded in the fixture so the port uses it.
const TOOL_BASE = ["read", "bash", "edit", "write"];
const toolListCases = toolCorpus.map((entries) => ({
		entries,
		is_modifier: entries.map((entry) => isToolModifier(entry)),
		error: getToolListError(entries) ?? null,
		applied_to_empty: applyToolModifiers([], entries),
		base: TOOL_BASE,
		// The base is recorded alongside the answer, so the Rust test applies the modifiers to the SAME
		// base rather than assuming one: `DEFAULT_TOOL_NAMES` is four entries, and a hardcoded two
		// would make the comparison a test of the base rather than of the rule.
		applied_to_defaults: applyToolModifiers(TOOL_BASE, entries),
	}));

	return {
		synth_provider: SYNTH,
		synth_models: SYNTH_MODELS,
		find_initial_model: findInitialModelCases,
		create_session: sessionCases,
		services: {
			cwd: normalize(servicesValid.cwd),
			agent_dir: normalize(servicesValid.agentDir),
			members: Object.keys(servicesValid).sort(),
			valid_diagnostics: servicesValid.diagnostics.map(normalizeDiagnostic),
			broken_diagnostics: servicesBroken.diagnostics.map((diagnostic) =>
				normalizeDiagnostic({ type: diagnostic.type, message: diagnostic.message }),
			),
		},
		tool_lists: toolListCases,
		import_error: new SessionImportFileNotFoundError("/tmp/missing.jsonl").message,
	};
}

/**
 * A temp path with the random part replaced, so the fixture is machine-independent.
 *
 * The Rust test substitutes its own root back in. Two placeholders: `$REPO` for the checkout and `$ROOT`
 * for the scratch directory the fixture's `agentDir` lives in.
 */
function normalize(value) {
	return value
		.replace(new RegExp(REPOSITORY_ROOT, "g"), "$REPO")
		.replace(/\/tmp\/pi-chain-[A-Za-z0-9]+/g, "$ROOT")
		.replace(/\/home\/malachi\/\.hermes\/cache\/scratch\/pi-chain-[A-Za-z0-9]+/g, "$ROOT");
}

function normalizeDiagnostic(diagnostic) {
	return { type: diagnostic.type, message: normalize(diagnostic.message) };
}
