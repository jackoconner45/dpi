// Golden values for the coding agent's configuration layer.
//
// Loads `packages/coding-agent/src` and the `packages/ai/src` modules it imports (Node 26 strips the
// types), and records what the original computes for every pure function this slice ports:
//
//   1. `settingsSchema` — `JSON.stringify(SettingsSchema)`, which is the body of the generated
//      `schemas/settings.schema.json` before `generate-schemas.ts` adds `$id`/`$defs`. Compared byte
//      for byte.
//   2. `settingsCases` — `Compile(SettingsSchema).Check` and `Errors()` for a corpus of valid and
//      invalid documents, so the port's checker and its message text are compared, not just the
//      verdict.
//   3. `modelSchema` — `JSON.stringify(ModelsConfigSchema)` with every `compat` subtree replaced by
//      `{"compatOmitted":true}`: `compat` is `pi-ai`'s 742-line superset, which `pi-ai-core` models as
//      an open object, so everything else is compared and that subtree is not. The projection is
//      applied to both sides by the same rule, stated here once.
//   4. `modelCases` — `ModelConfig.load` for a file per case: the provider ids it exposes and the
//      exact error text it reports, with the file's own path normalised to `{file}`.
//   5. `configValueCases` — the parse, the env-var queries, `resolveConfigValue`,
//      `resolveConfigValueUncached`, `resolveConfigValueOrThrow`'s message and `resolveHeaders`, all
//      against an explicit `env` map plus variable names no process sets.
//   6. `providerCases` — `findMatchingProviders` over one provider list, and `compareProviders` /
//      `PREFERRED_PROVIDER_IDS` over name lists that probe collation.
//   7. `radiusCases` — `normalizeRadiusGatewayUrl`, `RADIUS_MCP_URL`, and the gateway override rule
//      with each value of `PI_RADIUS_GATEWAY`.
//   8. `defaults` — `SETTINGS_DEFAULTS` as JSON, the thinking-level constants, and the
//      `PI_EXPERIMENTAL` rule.
//   9. `manifestCases` — `readPiManifest` for a package.json per case.
//  10. `install` — the real `detectInstallMethod()`, `process.execPath`, the app-name constants, the
//      share viewer rule, and the self-update command each install method produces for a package
//      this install does not match (so the uninstall step is included).
//
// Usage: node tools/gen-golden.mjs coding_agent_config crates/dpi-coding-agent/tests/fixtures/coding_agent_config.json

import { registerHooks } from "node:module";
import { mkdirSync, writeFileSync } from "node:fs";

// The workspace packages resolve to `dist/`, which a source checkout does not have. Each has a
// `source` condition; these maps are the same resolution `tools/suites/agent.mjs` uses.
registerHooks({
	resolve(specifier, context, nextResolve) {
		const map = {
			"@earendil-works/pi-schema": "packages/schema/src/index.ts",
			"@earendil-works/pi-schema/formats": "packages/schema/src/formats/index.ts",
			"@earendil-works/pi-telemetry": "packages/telemetry/src/index.ts",
		};
		if (map[specifier]) {
			return { url: `file:///home/malachi/pi/${map[specifier]}`, shortCircuit: true };
		}
		if (specifier.startsWith("@earendil-works/pi-ai/")) {
			const sub = specifier.slice("@earendil-works/pi-ai/".length);
			return { url: `file:///home/malachi/pi/packages/ai/src/${sub}.ts`, shortCircuit: true };
		}
		return nextResolve(specifier, context);
	},
});

const CODING_AGENT = "/home/malachi/pi/packages/coding-agent/src";
const FIXTURE_ROOT = "/tmp/pi-coding-agent-config-oracle";

/** The `compat` subtree as it is projected on both sides. */
function projectCompat(value, key = "") {
	if (Array.isArray(value)) return value.map((item) => projectCompat(item, key));
	if (value === null || typeof value !== "object") return value;
	if (key === "compat") return { compatOmitted: true };
	const out = {};
	for (const [name, child] of Object.entries(value)) out[name] = projectCompat(child, name);
	return out;
}

/** One TypeBox validation failure, in the fields the port reproduces. */
function recordErrors(errors) {
	return errors.map((error) => ({
		path: error.instancePath,
		keyword: error.keyword,
		message: error.message,
		params: error.params ?? {},
	}));
}

export async function generate() {
	mkdirSync(FIXTURE_ROOT, { recursive: true });

	const { Compile } = await import("/home/malachi/pi/node_modules/typebox/build/compile/index.mjs");
	const { SettingsSchema } = await import(`${CODING_AGENT}/core/settings-schema.ts`);
	const { SETTINGS_DEFAULTS } = await import(`${CODING_AGENT}/core/settings-defaults.ts`);
	const { ModelsConfigSchema, ModelConfig } = await import(`${CODING_AGENT}/core/model-config.ts`);
	const { readPiManifest } = await import(`${CODING_AGENT}/core/pi-manifest.ts`);
	const { PREFERRED_PROVIDER_IDS, compareProviders, isPreferredProvider } = await import(
		`${CODING_AGENT}/core/preferred-providers.ts`
	);
	const { findMatchingProviders } = await import(`${CODING_AGENT}/core/provider-matching.ts`);
	const { RADIUS_MCP_URL, getRadiusGatewayUrl } = await import(`${CODING_AGENT}/core/radius.ts`);
	// `normalizeRadiusGatewayUrl` is `pi-ai`'s, re-exported through `core/radius.ts`'s import only;
	// the module is imported directly so the comparison is of the real rule.
	const { normalizeRadiusGatewayUrl } = await import(
		"@earendil-works/pi-ai/providers/radius-config"
	);
	const { DEFAULT_THINKING_LEVEL, THINKING_LEVEL_OPTIONS } = await import(`${CODING_AGENT}/core/defaults.ts`);
	const { areExperimentalFeaturesEnabled } = await import(`${CODING_AGENT}/core/experimental.ts`);
	const config = await import(`${CODING_AGENT}/config.ts`);
	const resolveConfigValueModule = await import(`${CODING_AGENT}/core/resolve-config-value.ts`);

	const settingsValidator = Compile(SettingsSchema);
	const settingsCases = SETTINGS_CASES.map((document) => {
		const json = JSON.stringify(document);
		return {
			json,
			valid: settingsValidator.Check(document),
			errors: recordErrors(settingsValidator.Errors(document)),
		};
	});

	const modelCases = [];
	for (const [name, content] of Object.entries(MODEL_CASES)) {
		const path = `${FIXTURE_ROOT}/models-${name}.json`;
		writeFileSync(path, content);
		const loaded = await ModelConfig.load(path);
		modelCases.push({
			name,
			content,
			providers: loaded.getProviderIds(),
			error: loaded.getError() ? loaded.getError().replaceAll(path, "{file}") : null,
		});
	}

	const ENV = {
		PI_ORACLE_SET: "set-value",
		PI_ORACLE_BLANK: "",
	};
	const configValueCases = [];
	for (const config of [...CONFIG_VALUE_INPUTS, ...RESOLVE_INPUTS]) {
		const env = { ...ENV };
		let thrown = null;
		let resolvedOrThrow;
		try {
			resolvedOrThrow = resolveConfigValueModule.resolveConfigValueOrThrow(config, "API key", env);
		} catch (error) {
			thrown = error.message;
		}
		configValueCases.push({
			config,
			envVarName: resolveConfigValueModule.getConfigValueEnvVarName(config) ?? null,
			envVarNames: resolveConfigValueModule.getConfigValueEnvVarNames(config),
			missing: resolveConfigValueModule.getMissingConfigValueEnvVarNames(config, env),
			isCommand: resolveConfigValueModule.isCommandConfigValue(config),
			configured: resolveConfigValueModule.isConfigValueConfigured(config, env),
			resolved: resolveConfigValueModule.resolveConfigValue(config, env) ?? null,
			resolvedUncached: resolveConfigValueModule.resolveConfigValueUncached(config, env) ?? null,
			resolvedOrThrow: resolvedOrThrow ?? null,
			thrown,
		});
	}

	const headerCases = [];
	for (const headers of HEADER_CASES) {
		let thrown = null;
		let resolvedOrThrow;
		try {
			resolvedOrThrow = resolveConfigValueModule.resolveHeadersOrThrow(headers, "Provider", ENV) ?? null;
		} catch (error) {
			thrown = error.message;
		}
		headerCases.push({
			headers,
			resolved: resolveConfigValueModule.resolveHeaders(headers, ENV) ?? null,
			resolvedOrThrow,
			thrown,
		});
	}

	const PROVIDERS = [
		{ id: "anthropic", name: "Anthropic" },
		{ id: "openai", name: "OpenAI" },
		{ id: "openrouter", name: "OpenRouter" },
		{ id: "radius", name: "Radius" },
		{ id: "google", name: "Google" },
		{ id: "Z.AI", name: " Z.AI " },
		{ id: "xai", name: "xAI" },
	];
	const matchCases = [
		"anthropic",
		"ANTHROPIC",
		"  Anthropic  ",
		"openai",
		"open router",
		"radius",
		"RADIUS",
		"z.ai",
		" Z.AI ",
		"xai",
		"",
		"   ",
		"nope",
	].map((reference) => ({
		reference,
		matched: findMatchingProviders(PROVIDERS, reference).map((provider) => provider.id),
	}));

	// Each display name doubles as its id, lowercased, so the preferred-partner rank is exercised
	// along with the collation order.
	const sortCases = SORT_LISTS.map((names) => {
		const providers = names.map((name) => ({ id: name.toLowerCase(), name }));
		return {
			names,
			sorted: [...providers].sort(compareProviders).map((provider) => provider.name),
		};
	});

	const radiusCases = RADIUS_INPUTS.map((value) => ({
		value,
		normalized: normalizeRadiusGatewayUrl(value),
	}));
	const radiusGatewayCases = RADIUS_GATEWAY_VALUES.map((value) => {
		const had = Object.hasOwn(process.env, "PI_RADIUS_GATEWAY");
		const previous = process.env.PI_RADIUS_GATEWAY;
		if (value === undefined) delete process.env.PI_RADIUS_GATEWAY;
		else process.env.PI_RADIUS_GATEWAY = value;
		const resolved = getRadiusGatewayUrl();
		if (had) process.env.PI_RADIUS_GATEWAY = previous;
		else delete process.env.PI_RADIUS_GATEWAY;
		return { value: value ?? null, resolved };
	});

	const experimentalCases = [];
	for (const value of [undefined, "1", "0", "true", ""]) {
		const had = Object.hasOwn(process.env, "PI_EXPERIMENTAL");
		const previous = process.env.PI_EXPERIMENTAL;
		if (value === undefined) delete process.env.PI_EXPERIMENTAL;
		else process.env.PI_EXPERIMENTAL = value;
		experimentalCases.push({ value: value ?? null, enabled: areExperimentalFeaturesEnabled() });
		if (had) process.env.PI_EXPERIMENTAL = previous;
		else delete process.env.PI_EXPERIMENTAL;
	}

	const manifestCases = Object.entries(MANIFEST_CASES).map(([name, content]) => {
		const path = `${FIXTURE_ROOT}/manifest-${name}.json`;
		writeFileSync(path, content);
		return { name, content: content.replace(/^\uFEFF/, ""), manifest: readPiManifest(path) };
	});

	// `config.ts` derives its app constants once, at module load, from the real package.json, so a
	// per-file derivation is not observable without a subprocess. What is recorded is the real
	// install's answer plus the helpers that are pure: path expansion, the configured-command
	// placeholders, and the display line a step builds.
	const INSTALLED = config.PACKAGE_NAME;
	const expandCases = [
		"/absolute/x",
		"relative/x",
		"file:///tmp/a%20b",
		"~/x",
	];
	const tildeCases = expandCases.map((value) => ({ value, expanded: config.expandTildePath(value) }));
	const stepCases = [
		["npm", "install", "-g", "a b", "{installSpec}"],
		["mise", "use", "-g", "npm:{packageName}@{version}", "{installSpec}", "{version}"],
		["pi", "update", "{packageName}", "{version}", "{installSpec}"],
	].map((argv) => ({
		argv,
		packageName: INSTALLED,
		version: "1.6.1",
		step: config.makeConfiguredSelfUpdateCommand(argv, { packageName: INSTALLED, version: "1.6.1" }),
	}));
	// `getConfiguredSelfUpdateArgv` reads `PI_SELF_UPDATE_COMMAND`; the recorded answers are for it
	// unset (the environment is restored afterwards).
	const hadSelfUpdate = Object.hasOwn(process.env, "PI_SELF_UPDATE_COMMAND");
	const previousSelfUpdate = process.env.PI_SELF_UPDATE_COMMAND;
	delete process.env.PI_SELF_UPDATE_COMMAND;
	const configuredArgv = [
		config.getConfiguredSelfUpdateArgv(undefined) ?? null,
		config.getConfiguredSelfUpdateArgv([]) ?? null,
		config.getConfiguredSelfUpdateArgv(["npm", "install", "-g"]) ?? null,
	];
	if (hadSelfUpdate) process.env.PI_SELF_UPDATE_COMMAND = previousSelfUpdate;

	return {
		settingsSchema: JSON.stringify(SettingsSchema),
		settingsCases,
		modelSchema: JSON.stringify(projectCompat(ModelsConfigSchema)),
		modelCases,
		configValueCases,
		headerCases,
		providerCases: {
			preferred: PREFERRED_PROVIDER_IDS,
			preferredFlags: ["radius", "openrouter", "anthropic", "Radius"].map((id) => ({
				id,
				preferred: isPreferredProvider(id),
			})),
			matchCases,
			sortCases,
		},
		radiusCases,
		radiusGatewayCases,
		radiusMcpUrl: RADIUS_MCP_URL,
		defaults: {
			settings: JSON.parse(JSON.stringify(SETTINGS_DEFAULTS)),
			defaultThinkingLevel: DEFAULT_THINKING_LEVEL,
			thinkingLevelOptions: [...THINKING_LEVEL_OPTIONS],
			experimental: experimentalCases,
		},
		manifestCases,
		install: {
			execPath: process.execPath,
			method: config.detectInstallMethod(),
			packageName: INSTALLED,
			appName: config.APP_NAME,
			appTitle: config.APP_TITLE,
			configDirName: config.CONFIG_DIR_NAME,
			envAgentDir: config.ENV_AGENT_DIR,
			envSessionDir: config.ENV_SESSION_DIR,
			shareViewerUrl: config.getShareViewerUrl("gist-id"),
			moduleDir: deliveryModuleDir(),
			tildeCases,
			stepCases,
			configuredArgv,
			updateInstruction: config.getUpdateInstruction(INSTALLED),
			unavailableInstruction: config.getSelfUpdateUnavailableInstruction(INSTALLED),
		},
	};
}

/**
 * The checkout's own `packages/coding-agent/src`, which is what `__dirname` is for `config.ts` when
 * the suite loads it from source.
 */
function deliveryModuleDir() {
	return CODING_AGENT;
}

// The settings corpus: every keyword the schema uses, each with a valid and an invalid probe.
const SETTINGS_CASES = [
	{},
	{ $schema: "https://pi.dev/schemas/settings.schema.json" },
	{ $schema: 5 },
	{ lastChangelogVersion: "1.2.3" },
	{ extensionChangelogVersions: { "@scope/pkg": "1.0.0" } },
	{ extensionChangelogVersions: { "@scope/pkg": 1 } },
	{ extensionChangelogVersions: [] },
	{ defaultProvider: "anthropic" },
	{ defaultModel: "claude-sonnet-4" },
	{ defaultThinkingLevel: "medium" },
	{ defaultThinkingLevel: "ultra" },
	{ modelThinkingLevels: { "anthropic/claude": "max" } },
	{ modelThinkingLevels: { "anthropic/claude": 5 } },
	{ modelThinkingLevels: [] },
	{ transport: "auto" },
	{ transport: "websocket-cached" },
	{ transport: "websocket-cached2" },
	{ sessionShareDestination: "radius" },
	{ sessionShareDestination: "gist" },
	{ sessionShareDestination: "github" },
	{ steeringMode: "all" },
	{ steeringMode: "one-at-a-time" },
	{ steeringMode: "two" },
	{ followUpMode: "all" },
	{ followUpMode: true },
	{ theme: "dark" },
	{ theme: 5 },
	{ theme: null },
	{ compaction: {} },
	{ compaction: { enabled: true } },
	{ compaction: { enabled: 1 } },
	{ compaction: { reserveTokens: 0 } },
	{ compaction: { reserveTokens: -1 } },
	{ compaction: { reserveTokens: 1.5 } },
	{ compaction: { reserveTokens: 9007199254740991 } },
	{ compaction: { reserveTokens: 9007199254740992 } },
	{ compaction: { keepRecentTokens: -5 } },
	{ compaction: { modelOverrides: { "provider/model": { reserveTokens: 5 } } } },
	{ compaction: { modelOverrides: { "provider/model": { reserveTokens: -5 } } } },
	{ compaction: { modelOverrides: { "provider/model": 5 } } },
	{ compaction: { modelOverrides: [] } },
	{ compaction: "x" },
	{ compaction: null },
	{ compaction: { unknownMember: 1 } },
	{ branchSummary: { reserveTokens: 1 } },
	{ branchSummary: { reserveTokens: "1" } },
	{ branchSummary: { skipPrompt: false } },
	{ branchSummary: { skipPrompt: 0 } },
	{ retry: { enabled: false } },
	{ retry: { maxRetries: -1 } },
	{ retry: { maxRetries: 1.5 } },
	{ retry: { baseDelayMs: 1 } },
	{ retry: { maxAgentDelayMs: 1 } },
	{ retry: { provider: { timeoutMs: 5 } } },
	{ retry: { provider: { maxRetries: 2 } } },
	{ retry: { provider: { maxRetryDelayMs: "x" } } },
	{ retry: { provider: { maxRetryDelayMs: 0 } } },
	{ retry: { maxDelayMs: 5 } },
	{ retry: { maxDelayMs: "5" } },
	{ hideThinkingBlock: true },
	{ hideThinkingBlock: 0 },
	{ externalEditor: "vim" },
	{ externalEditor: false },
	{ shellPath: "/bin/bash" },
	{ shellPath: [] },
	{ quietStartup: true },
	{ quietStartup: "header" },
	{ quietStartup: "headerx" },
	{ defaultProjectTrust: "always" },
	{ defaultProjectTrust: "never" },
	{ defaultProjectTrust: "sometimes" },
	{ shellCommandPrefix: "source ~/.aliases" },
	{ shellCommandPrefix: null },
	{ npmCommand: [] },
	{ npmCommand: ["mise", "exec", "node@20", "--", "npm"] },
	{ npmCommand: [1] },
	{ npmCommand: "npm" },
	{ selfUpdateCommand: ["mise", "use", "-g", "npm:{packageName}@{version}"] },
	{ selfUpdateCommand: [] },
	{ selfUpdateCommand: "mise" },
	{ collapseChangelog: true },
	{ collapseChangelog: "true" },
	{ enableAnalytics: false },
	{ trackingId: "abc" },
	{ packages: [] },
	{ packages: ["npm:@scope/pkg"] },
	{ packages: [{ source: "git:github.com/x/y" }] },
	{ packages: [{ source: "x", autoload: false }] },
	{ packages: [{ source: "x", autoload: "no" }] },
	{
		packages: [
			{
				source: "x",
				extensions: ["a"],
				skills: ["b"],
				prompts: ["c"],
				themes: ["d"],
			},
		],
	},
	{ packages: [{ source: "x", extensions: "a" }] },
	{ packages: [{}] },
	{ packages: [5] },
	{ packages: "x" },
	{ packages: [null] },
	{ extensions: ["a"] },
	{ extensions: ["a", 2] },
	{ extensions: {} },
	{ deviceId: "d" },
	{ deviceId: 5 },
	{ skills: [] },
	{ skills: ["a", "b"] },
	{ skills: [1] },
	{ skills: {} },
	{ skills: { enableSkillCommands: true } },
	{ skills: { enableSkillCommands: "yes" } },
	{ skills: { customDirectories: ["a"] } },
	{ skills: { customDirectories: [1] } },
	{ skills: 5 },
	{ prompts: ["a"] },
	{ themes: ["t"] },
	{ enableSkillCommands: true },
	{ enableSkillCommands: null },
	{ terminal: {} },
	{ terminal: { showImages: true } },
	{ terminal: { imageWidthCells: 60 } },
	{ terminal: { imageWidthCells: "60" } },
	{ terminal: { clearOnShrink: true } },
	{ terminal: { showTerminalProgress: false } },
	{ terminal: { hyperlinks: true } },
	{ terminal: { hyperlinks: "auto" } },
	{ terminal: { hyperlinks: "no" } },
	{ terminal: { images: "kitty" } },
	{ terminal: { images: "iterm2" } },
	{ terminal: { images: "auto" } },
	{ terminal: { images: false } },
	{ terminal: { images: true } },
	{ terminal: { trueColor: "auto" } },
	{ terminal: { trueColor: false } },
	{ terminal: { trueColor: "no" } },
	{ terminal: 5 },
	{ images: { autoResize: false } },
	{ images: { blockImages: true } },
	{ images: { blockImages: "true" } },
	{ enabledModels: ["anthropic/*"] },
	{ enabledModels: [1] },
	{ defaultTools: ["read", "+bash", "-ls"] },
	{ defaultTools: "read" },
	{ doubleEscapeAction: "fork" },
	{ doubleEscapeAction: "tree" },
	{ doubleEscapeAction: "none" },
	{ doubleEscapeAction: "exit" },
	{ treeFilterMode: "no-tools" },
	{ treeFilterMode: "user-only" },
	{ treeFilterMode: "labeled-only" },
	{ treeFilterMode: "all" },
	{ treeFilterMode: "some" },
	{ thinkingBudgets: { minimal: 1, low: 2, medium: 3, high: 4 } },
	{ thinkingBudgets: { minimal: "1" } },
	{ thinkingBudgets: { xhigh: 1 } },
	{ editorPaddingX: 0 },
	{ editorPaddingX: -1 },
	{ editorPaddingX: 2.5 },
	{ outputPad: 0 },
	{ outputPad: 1 },
	{ outputPad: 2 },
	{ outputPad: "1" },
	{ autocompleteMaxVisible: 5 },
	{ autocompleteMaxVisible: 5.5 },
	{ showHardwareCursor: true },
	{ showHardwareCursor: "yes" },
	{ markdown: { codeBlockIndent: "    " } },
	{ markdown: { codeBlockIndent: 2 } },
	{ markdown: { mermaid: "off" } },
	{ markdown: { mermaid: "final" } },
	{ markdown: { mermaid: "streaming" } },
	{ markdown: { mermaid: "never" } },
	{ warnings: { anthropicExtraUsage: false } },
	{ warnings: { anthropicExtraUsage: "no" } },
	{ notices: { cacheMisses: true, cacheWarming: true, compactionCosts: true, reasoningDrops: true } },
	{ notices: { cacheMisses: 1 } },
	{ codemode: { mode: "on" } },
	{ codemode: { mode: "only" } },
	{ codemode: { mode: "off" } },
	{ codemode: { inlineBudget: 0 } },
	{ codemode: { inlineBudget: -1 } },
	{ codemode: { inlineBudget: 1.5 } },
	{ sessionDir: "/tmp/sessions" },
	{ sessionDir: 5 },
	{ httpProxy: "http://proxy.local:3128" },
	{ httpProxy: 5 },
	{ httpIdleTimeoutMs: 0 },
	{ httpIdleTimeoutMs: 0.5 },
	{ httpIdleTimeoutMs: -1 },
	{ httpIdleTimeoutMs: "disabled" },
	{ httpIdleTimeoutMs: "off" },
	{ httpIdleTimeoutMs: true },
	{ cacheWarming: "off" },
	{ cacheWarming: "streaming" },
	{ cacheWarming: "idle" },
	{ cacheWarming: "always" },
	{ websocketConnectTimeoutMs: 1000 },
	{ websocketConnectTimeoutMs: "disabled" },
	{ websocketConnectTimeoutMs: -2 },
	{ tuiMode: "regular" },
	{ tuiMode: "fullscreen" },
	{ tuiMode: "plain" },
	{ fullscreenExitOutput: "transcript" },
	{ fullscreenExitOutput: "resume-hint" },
	{ fullscreenExitOutput: "other" },
	{ fullscreenScrollbar: "auto" },
	{ fullscreenScrollbar: "always" },
	{ fullscreenScrollbar: "hidden" },
	{ fullscreenScrollbar: "never" },
	{ fullscreenCopyOnSelect: false },
	{ fullscreenCopyOnSelect: 1 },
	{ fullscreenWheelScrollLines: 5 },
	{ fullscreenWheelScrollLines: 1.5 },
	{ fullscreenWheelScrollLines: "auto" },
	{ fullscreenWheelScrollLines: "off" },
	{ queueMode: "all" },
	{ queueMode: "one-at-a-time" },
	{ queueMode: "x" },
	{ websockets: true },
	{ websockets: "true" },
	{ showCacheMissNotices: true },
	{ showCacheMissNotices: 0 },
	{ "": 1 },
	{ unknownMember: { deep: [1, 2] } },
	[],
	"str",
	5,
	true,
	null,
];

// The `models.json` corpus, one file each.
const MODEL_CASES = {
	empty: '{"providers":{}}',
	noProviders: "{}",
	providersArray: '{"providers":[]}',
	schemaKey: '{"$schema":"https://pi.dev/schemas/models.schema.json","providers":{}}',
	schemaBad: '{"$schema":5,"providers":{}}',
	valid: JSON.stringify({
		providers: {
			local: {
				name: "Local",
				baseUrl: "http://localhost:8080/v1",
				apiKey: "$LOCAL_KEY",
				api: "openai-completions",
				headers: { "x-extra": "1" },
				authHeader: true,
				models: [
					{
						id: "model",
						name: "Model",
						api: "openai-completions",
						baseUrl: "http://localhost:8080/v1",
						reasoning: true,
						thinkingLevelMap: { off: null, low: "low", high: "high" },
						input: ["text", "image"],
						inputLimits: {
							maxRequestBytes: 1024,
							images: {
								resize: { maxWidth: 100, maxHeight: 100, maxBytes: 5, jpegQuality: 80 },
								maxPerMessage: 2,
								maxPerRequest: 3,
							},
						},
						cost: {
							input: 1,
							output: 2,
							cacheRead: 0.5,
							cacheWrite: 0,
							tiers: [
								{ inputTokensAbove: 1000, input: 1, output: 2, cacheRead: 0.5, cacheWrite: 0 },
							],
						},
						promptCache: { short: 300, long: 3600 },
						contextWindow: 128000,
						maxTokens: 16384,
						samplingParams: { temperature: 0.2 },
						samplingParamsByThinkingLevel: { low: { temperature: 0.1 } },
						headers: { "x-model": "v" },
					},
				],
				modelOverrides: { model: { name: "Model 2", reasoning: false, cost: { input: 1 } } },
			},
			radius: { oauth: "radius", baseUrl: "https://radius.pi.dev" },
		},
	}),
	pythonComments: '{\n  // a comment\n  "providers": { "a": { "apiKey": "k" } },\n}',
	unknownMembers: JSON.stringify({ providers: { local: { zzz: 1, models: [{ id: "m", zzz: 2 }] } }, other: 1 }),
	compatOpen: JSON.stringify({ providers: { local: { compat: { anything: [1, 2, { a: 3 }] } } } }),
	compatNotObject: JSON.stringify({ providers: { local: { compat: 5 } } }),
	oauthBad: JSON.stringify({ providers: { local: { oauth: "github" } } }),
	apiKeyEmpty: JSON.stringify({ providers: { local: { apiKey: "" } } }),
	apiKeyNumber: JSON.stringify({ providers: { local: { apiKey: 5 } } }),
	headersNumber: JSON.stringify({ providers: { local: { headers: { a: 1 } } } }),
	authHeaderBad: JSON.stringify({ providers: { local: { authHeader: "yes" } } }),
	nameEmpty: JSON.stringify({ providers: { local: { name: "" } } }),
	modelNoId: JSON.stringify({ providers: { local: { models: [{}] } } }),
	modelIdEmpty: JSON.stringify({ providers: { local: { models: [{ id: "" }] } } }),
	modelIdNumber: JSON.stringify({ providers: { local: { models: [{ id: 5 }] } } }),
	reasoningString: JSON.stringify({ providers: { local: { models: [{ id: "m", reasoning: "yes" }] } } }),
	thinkingMapNull: JSON.stringify({ providers: { local: { models: [{ id: "m", thinkingLevelMap: { off: null } }] } } }),
	thinkingMapBad: JSON.stringify({ providers: { local: { models: [{ id: "m", thinkingLevelMap: { off: 5 } }] } } }),
	thinkingMapUnknownLevel: JSON.stringify({ providers: { local: { models: [{ id: "m", thinkingLevelMap: { zzz: 1 } }] } } }),
	inputBad: JSON.stringify({ providers: { local: { models: [{ id: "m", input: ["audio"] }] } } }),
	inputNotArray: JSON.stringify({ providers: { local: { models: [{ id: "m", input: "text" }] } } }),
	contextZero: JSON.stringify({ providers: { local: { models: [{ id: "m", contextWindow: 0 }] } } }),
	maxTokensNegative: JSON.stringify({ providers: { local: { models: [{ id: "m", maxTokens: -1 }] } } }),
	costPartial: JSON.stringify({ providers: { local: { models: [{ id: "m", cost: { input: 1 } }] } } }),
	costComplete: JSON.stringify({
		providers: {
			local: { models: [{ id: "m", cost: { input: 1, output: 2, cacheRead: 3, cacheWrite: 4 } }] },
		},
	}),
	costTierPartial: JSON.stringify({
		providers: {
			local: {
				models: [
					{ id: "m", cost: { input: 1, output: 2, cacheRead: 3, cacheWrite: 4, tiers: [{ input: 1 }] } },
				],
			},
		},
	}),
	promptCacheZero: JSON.stringify({ providers: { local: { models: [{ id: "m", promptCache: { short: 0 } }] } } }),
	maxRequestBytesFraction: JSON.stringify({
		providers: { local: { models: [{ id: "m", inputLimits: { maxRequestBytes: 1.5 } }] } },
	}),
	maxRequestBytesZero: JSON.stringify({
		providers: { local: { models: [{ id: "m", inputLimits: { maxRequestBytes: 0 } }] } },
	}),
	jpegQualityHigh: JSON.stringify({
		providers: { local: { models: [{ id: "m", inputLimits: { images: { resize: { jpegQuality: 101 } } } }] } },
	}),
	samplingNotObject: JSON.stringify({ providers: { local: { models: [{ id: "m", samplingParams: [] }] } } }),
	samplingValues: JSON.stringify({
		providers: { local: { models: [{ id: "m", samplingParams: { a: [1], b: null } }] } },
	}),
	overridesNotObject: JSON.stringify({ providers: { local: { modelOverrides: [] } } }),
	modelsNotArray: JSON.stringify({ providers: { local: { models: {} } } }),
	overridePartialCost: JSON.stringify({ providers: { local: { modelOverrides: { m: { cost: { input: 1 } } } } } }),
	topLevelNull: "null",
	topLevelArray: "[]",
	parseError: "{",
};

// The config-value corpus: parse-only inputs, and inputs whose resolution is compared too.
const CONFIG_VALUE_INPUTS = [
	"sk-literal",
	"",
	"$",
	"$$",
	"$!",
	"$!cmd",
	"$$HOME",
	"$PI_ORACLE_SET",
	"${PI_ORACLE_SET}",
	"prefix-$PI_ORACLE_SET-suffix",
	"$PI_ORACLE_MISSING",
	"${PI_ORACLE_MISSING}",
	"${}",
	"${PI_ORACLE-SET}",
	"${",
	"${PI_ORACLE_SET",
	"$1",
	"$-x",
	"$A1_",
	"$PI_ORACLE_SET-$PI_ORACLE_SET",
	"$PI_ORACLE_SET-${PI_ORACLE_MISSING}-$PI_ORACLE_SET",
	"$PI_ORACLE_BLANK",
	"!echo hello",
	"!echo $PI_ORACLE_SET",
	"!exit 1",
	"a$",
	"${PI_ORACLE_SET}${PI_ORACLE_MISSING}",
];

const RESOLVE_INPUTS = ["!echo resolved"];

// The header corpus: resolution drops empty values, and the throwing variant reports the header name.
const HEADER_CASES = [
	null,
	{},
	{ "x-set": "$PI_ORACLE_SET", "x-literal": "literal" },
	{ "x-missing": "$PI_ORACLE_MISSING" },
	{ "x-blank": "$PI_ORACLE_BLANK", "x-literal": "literal" },
	{ "x-a": "$PI_ORACLE_SET", "x-missing": "$PI_ORACLE_MISSING" },
];

// Provider display-name lists that probe collation: case, punctuation, spacing and digits.
const SORT_LISTS = [
	["Radius", "OpenRouter", "Anthropic", "OpenAI", "Google", "xAI", "Z.AI"],
	["AI21", "AI 21", "A", "a", "Z", "z"],
	["_x", "9x", "-y", " y", "Ab", "aB", "AB", "ab"],
	["Mistral", "Moonshot AI", "amazon", "Azure", "baseten"],
	["OpenRouter", "radius", "OpenRouter2", "Radius"],
];

const RADIUS_INPUTS = [
	"radius.pi.dev",
	"https://radius.pi.dev/",
	"http://x//",
	"HTTPS://X/",
	"ftp://y",
	"x/y/",
	"",
	"https://a.b/c/d",
];

const RADIUS_GATEWAY_VALUES = [undefined, "", "gateway.example", "https://gw.example/"];

const MANIFEST_CASES = {
	noPi: '{"name":"x"}',
	piNotObject: '{"pi":5}',
	emptyPi: '{"pi":{}}',
	allFields: JSON.stringify({
		pi: {
			extensions: ["ext/a.ts"],
			skills: ["skills"],
			prompts: ["prompts"],
			themes: ["themes/dark.json"],
			changelogPath: "CHANGELOG.md",
		},
	}),
	oneFieldWrong: JSON.stringify({
		pi: { extensions: ["a"], skills: ["b", 1], prompts: [], themes: "x", changelogPath: 5 },
	}),
	notJson: "not json",
};

