// Golden values for `core/model-resolver.ts`: the reference resolver, the scope patterns, the CLI model
// and the initial-model order.
//
// The resolution order is the whole point of the module, and every branch of it is observable, so the
// corpus is built from a synthetic catalog with the shapes that make the branches reachable:
//
//   1. **Two providers offering one id.** `glm-5` on both `zai` and `openrouter` is the ambiguity case;
//      with `zai` authenticated it resolves to `zai`, and with neither it resolves to nothing and
//      reports how many were usable. The candidate order is recorded too, because it is what a
//      diagnostic lists.
//   2. **`provider/id` as a hint.** `zai/glm-5` names a provider *and* is the literal id of an
//      `openrouter` model, which is the case the module comment describes. All four usability shapes
//      are recorded.
//   3. **The thinking suffix.** `sonnet:high` splits; `qwen/qwen3-coder:exacto` does not, because the
//      whole text matches; `x:nonsense` under `strict` fails and under `lenient` warns.
//   4. **The custom-id fallback.** A provider that exists with no matching model builds a model from the
//      provider's default entry, and `--thinking` decides whether the suffix stays in the id.
//   5. **The scope patterns.** Globs against `provider/id` *and* the bare id, an exact id that happens
//      to contain `[`, a pattern that matches nothing, and a pattern that matches several providers.
//   6. **`findInitialModel`'s four steps.** A scoped model, a saved default with and without
//      credentials, the table preference, the first available, and nothing.
//
// `usable` is a predicate over provider ids, recorded per case, so the tie-breaking is compared rather
// than assumed: a case where every provider is usable and one where none is give different answers for
// the same text.
//
// Usage: node tools/gen-golden.mjs coding_agent_model_resolver \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_model_resolver.json

import { existsSync, mkdtempSync, writeFileSync } from "node:fs";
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

/**
 * The catalog: `provider/id/name`. Chosen so every branch of the resolver is reachable.
 *
 * The order matters for the recorded candidate lists, so it is fixed here rather than sorted: the
 * original walks the catalog it is handed.
 */
const CATALOG = [
	["anthropic", "claude-opus-5-5", "Claude Opus 5.5"],
	["anthropic", "claude-sonnet-4-5", "Claude Sonnet 4.5"],
	["anthropic", "claude-sonnet-4-5-20250929", "Claude Sonnet 4.5 (20250929)"],
	["anthropic", "claude-haiku-4-latest", "Claude Haiku 4 latest"],
	["openai", "gpt-6.2-sol", "GPT 6.2 Sol"],
	["openai", "gpt-6.1-mini", "GPT 6.1 mini"],
	["openai-codex", "gpt-6.2-sol", "GPT 6.2 Sol (Codex)"],
	["zai", "glm-5", "GLM 5"],
	["openrouter", "glm-5", "GLM 5 (OpenRouter)"],
	["openrouter", "zai/glm-5", "GLM 5 via gateway"],
	["openrouter", "qwen/qwen3-coder:exacto", "Qwen3 Coder Exacto"],
	["openrouter", "bracketed-model[1m]", "Bracketed"],
	["google", "gemini-4-argon", "Gemini 4 Argon"],
	["deepseek", "deepseek-v4-pro", "DeepSeek V4 Pro"],
	["groq", "llama-3-70b", "Llama 3 70B"],
	["cerebras", "llama-3-70b", "Llama 3 70B (Cerebras)"],
	["xiaomi", "mimo-v2.6-pro", "MiMo V2.6 Pro"],
	["moonshotai", "kimi-k2.7-code", "Kimi K2.7 Code"],
	["radius", "balanced", "Balanced"],
	// A provider the preference table does not name, so `findInitialModel`'s last step is reachable.
	["custom", "whatever", "Whatever"],
];

/** The models as the recorded contract sees them: three identifying fields. */
const MODELS = CATALOG.map(([provider, id, name]) => ({ provider, id, name }));

const identifier = (model) => (model ? `${model.provider}/${model.id}` : null);

/** A resolution result, with the model reduced to `provider/id`. */
function recordResult(result) {
	if (result.status === "resolved") {
		return {
			status: "resolved",
			model: identifier(result.model),
			thinkingLevel: result.thinkingLevel ?? null,
			warning: result.warning ?? null,
		};
	}
	if (result.status === "ambiguous") {
		return {
			status: "ambiguous",
			candidates: result.candidates.map(identifier),
			usableCount: result.usableCount,
			thinkingLevel: result.thinkingLevel ?? null,
			warning: result.warning ?? null,
		};
	}
	return {
		status: "not-found",
		target: result.target
			? {
					provider: result.target.provider,
					providerModels: result.target.providerModels.map(identifier),
					modelText: result.target.modelText,
					modelId: result.target.modelId,
					thinkingLevel: result.target.thinkingLevel ?? null,
				}
			: null,
	};
}

/** The reference cases: text, an optional provider constraint, and which providers are usable. */
const REFERENCE_CASES = [
	{ text: "glm-5", thinkingSuffix: "strict", fuzzy: true, usable: ["zai", "openrouter"] },
	{ text: "glm-5", thinkingSuffix: "strict", fuzzy: true, usable: ["zai"] },
	{ text: "glm-5", thinkingSuffix: "strict", fuzzy: true, usable: ["openrouter"] },
	{ text: "glm-5", thinkingSuffix: "strict", fuzzy: true, usable: [] },
	{ text: "zai/glm-5", thinkingSuffix: "strict", fuzzy: true, usable: ["zai", "openrouter"] },
	{ text: "zai/glm-5", thinkingSuffix: "strict", fuzzy: true, usable: ["openrouter"] },
	{ text: "zai/glm-5", thinkingSuffix: "strict", fuzzy: true, usable: [] },
	{ text: "openrouter/zai/glm-5", thinkingSuffix: "strict", fuzzy: true, usable: ["openrouter"] },
	{ text: "claude-opus-5-5", thinkingSuffix: "strict", fuzzy: true, usable: [] },
	{ text: "claude-opus-5-5:high", thinkingSuffix: "strict", fuzzy: true, usable: [] },
	{ text: "claude-opus-5-5:off", thinkingSuffix: "strict", fuzzy: true, usable: [] },
	{ text: "claude-opus-5-5:nonsense", thinkingSuffix: "strict", fuzzy: true, usable: [] },
	{ text: "claude-opus-5-5:nonsense", thinkingSuffix: "lenient", fuzzy: true, usable: [] },
	{ text: "claude-opus-5-5:nonsense", thinkingSuffix: "none", fuzzy: true, usable: [] },
	{ text: "qwen/qwen3-coder:exacto", thinkingSuffix: "strict", fuzzy: true, usable: [] },
	{ text: "qwen/qwen3-coder:exacto", thinkingSuffix: "strict", fuzzy: false, usable: [] },
	{ text: "sonnet", thinkingSuffix: "strict", fuzzy: true, usable: [] },
	{ text: "sonnet", thinkingSuffix: "strict", fuzzy: false, usable: [] },
	{ text: "sonnet:high", thinkingSuffix: "strict", fuzzy: true, usable: [] },
	{ text: "haiku", thinkingSuffix: "strict", fuzzy: true, usable: [] },
	{ text: "Claude Opus", thinkingSuffix: "strict", fuzzy: true, usable: [] },
	{ text: "CLAUDE-OPUS-5-5", thinkingSuffix: "strict", fuzzy: true, usable: [] },
	{ text: "llama", thinkingSuffix: "strict", fuzzy: true, usable: ["groq", "cerebras"] },
	{ text: "llama", thinkingSuffix: "strict", fuzzy: true, usable: ["groq"] },
	{ text: "llama", thinkingSuffix: "strict", fuzzy: true, usable: [] },
	{ text: "llama:low", thinkingSuffix: "strict", fuzzy: true, usable: ["groq"] },
	{ text: "gpt-6.2-sol", thinkingSuffix: "strict", fuzzy: true, usable: ["openai"] },
	{ text: "gpt-6.2-sol", thinkingSuffix: "strict", fuzzy: true, usable: ["openai-codex"] },
	{ text: "gpt-6.2-sol", thinkingSuffix: "strict", fuzzy: true, usable: ["openai", "openai-codex"] },
	{ text: "openai/gpt-6.2-sol", thinkingSuffix: "strict", fuzzy: true, usable: [] },
	{ text: "bracketed-model[1m]", thinkingSuffix: "strict", fuzzy: true, usable: [] },
	{ text: "nonexistent-model", thinkingSuffix: "strict", fuzzy: true, usable: [] },
	{ text: "nonexistent-model", thinkingSuffix: "strict", fuzzy: false, usable: [] },
	{ text: "zai/nonexistent", thinkingSuffix: "strict", fuzzy: true, usable: ["zai"] },
	{ text: "zai/nonexistent:high", thinkingSuffix: "strict", fuzzy: true, usable: ["zai"] },
	{ text: "zai/nonexistent:high", thinkingSuffix: "none", fuzzy: true, usable: ["zai"] },
	{ text: "glm-5:high", thinkingSuffix: "strict", fuzzy: true, usable: ["zai"] },
	{ text: "  glm-5  ", thinkingSuffix: "strict", fuzzy: true, usable: ["zai"] },
	{ text: "", thinkingSuffix: "strict", fuzzy: true, usable: [] },
	{ text: "GLM-5", thinkingSuffix: "strict", fuzzy: true, usable: ["zai"] },
	{ text: "glm", thinkingSuffix: "strict", fuzzy: true, usable: ["zai", "openrouter"] },
	{ text: "provider/glm-5", thinkingSuffix: "strict", fuzzy: true, usable: [] },
	// A provider constraint narrows the pool before anything else.
	{ text: "glm-5", provider: "zai", thinkingSuffix: "strict", fuzzy: true, usable: [] },
	{ text: "glm-5", provider: "openrouter", thinkingSuffix: "strict", fuzzy: true, usable: [] },
	{ text: "glm-5", provider: "ZAI", thinkingSuffix: "strict", fuzzy: true, usable: [] },
	{ text: "glm-5", provider: "unknown", thinkingSuffix: "strict", fuzzy: true, usable: [] },
	{ text: "zai/glm-5", provider: "openrouter", thinkingSuffix: "strict", fuzzy: true, usable: [] },
	{ text: "nonexistent", provider: "zai", thinkingSuffix: "strict", fuzzy: true, usable: [] },
];

/** The `--models` pattern cases. */
const SCOPE_CASES = [
	[],
	["glm-5"],
	["zai/glm-5"],
	["xai/*"],
	["anthropic/*"],
	["anthropic/claude-*"],
	["*sonnet*"],
	["*opus*"],
	["*nonexistent*"],
	["sonnet:high"],
	["anthropic/*:high"],
	["glm-5:high"],
	["glm-5:nonsense"],
	["claude-opus-5-5,glm-5"],
	["glm-5", "glm-5"],
	["claude-opus-5-5", "claude-opus-5-5"],
	["bracketed-model[1m]"],
	["bracketed-model*"],
	["llama"],
	["llama-3-70b"],
	["gpt-6.2-sol"],
	["gpt-6.2-sol*"],
	["zai/glm?"],
	["?lm-5"],
	["[gz]lm-5"],
	["{zai,openrouter}/glm-5"],
	["**/glm-5"],
	["zai/**"],
	["*"],
	[""],
	["anthropic/"],
	["::"],
	["glm-5:off"],
];

/** The CLI model cases. */
const CLI_CASES = [
	{ label: "no model asked for" },
	{ label: "explicit provider and model", cliProvider: "openai", cliModel: "gpt-6.2-sol", auth: ["openai"] },
	{ label: "provider spelled differently", cliProvider: "OpenAI", cliModel: "gpt-6.2-sol", auth: ["openai"] },
	{ label: "unknown provider", cliProvider: "nope", cliModel: "gpt-6.2-sol" },
	{ label: "ambiguous across two providers", cliModel: "gpt-6.2-sol", auth: ["openai", "openai-codex"] },
	{ label: "ambiguous with one authenticated", cliModel: "gpt-6.2-sol", auth: ["openai"] },
	{ label: "ambiguous with none authenticated", cliModel: "gpt-6.2-sol", auth: [] },
	{ label: "inline key does not choose", cliModel: "gpt-6.2-sol", inlineApiKey: true },
	{ label: "inline key with an explicit provider", cliProvider: "openai", cliModel: "gpt-6.2-sol", inlineApiKey: true },
	{ label: "thinking suffix", cliModel: "claude-opus-5-5:high" },
	{ label: "thinking flag suppresses the suffix", cliModel: "claude-opus-5-5:high", cliThinking: "low" },
	{ label: "custom id under a provider", cliProvider: "zai", cliModel: "glm-6-ultra" },
	{ label: "custom id with a suffix", cliProvider: "zai", cliModel: "glm-6-ultra:high" },
	{ label: "custom id with a suffix and a flag", cliProvider: "zai", cliModel: "glm-6-ultra:high", cliThinking: "low" },
	{ label: "custom id with the off level", cliProvider: "zai", cliModel: "glm-6-ultra:off" },
	{ label: "provider prefix builds a custom id", cliModel: "zai/glm-6-ultra" },
	{ label: "unknown provider prefix", cliModel: "nope/whatever" },
	{ label: "no provider at all", cliModel: "whatever" },
	{ label: "provider with a path id", cliModel: "openrouter/zai/glm-6-ultra" },
	{ label: "exact match wins over the fallback", cliProvider: "zai", cliModel: "glm-5" },
	{ label: "fuzzy match wins over the fallback", cliModel: "sonnet" },
	{ label: "glob-free bracket id", cliModel: "bracketed-model[1m]" },
	{ label: "thinking suffix on an unknown model", cliModel: "whatever:high" },
	{ label: "empty model string", cliModel: "" },
	{ label: "empty catalog", cliModel: "gpt-6.2-sol", emptyCatalog: true },
];

/** The `findInitialModel` cases. */
const INITIAL_CASES = [
	{ label: "nothing configured", available: [] },
	{ label: "a scoped model wins", scoped: ["anthropic/claude-sonnet-4-5"], available: ["anthropic/claude-sonnet-4-5", "openai/gpt-6.2-sol"] },
	{
		label: "a scoped model carries its level",
		scoped: ["anthropic/claude-sonnet-4-5:high"],
		available: ["anthropic/claude-sonnet-4-5"],
	},
	{
		label: "a resume skips the scoped model",
		isContinuing: true,
		scoped: ["anthropic/claude-sonnet-4-5"],
		available: ["anthropic/claude-sonnet-4-5"],
	},
	{
		label: "a saved default with credentials",
		defaultProvider: "openai",
		defaultModelId: "gpt-6.2-sol",
		available: ["openai/gpt-6.2-sol"],
		auth: ["openai"],
	},
	{
		label: "a saved default without credentials",
		defaultProvider: "openai",
		defaultModelId: "gpt-6.2-sol",
		available: ["openai/gpt-6.2-sol"],
		auth: [],
	},
	{
		label: "a saved default with a per-model level",
		defaultProvider: "openai",
		defaultModelId: "gpt-6.2-sol",
		defaultThinkingLevel: "high",
		modelThinkingLevels: { "openai/gpt-6.2-sol": "low" },
		available: ["openai/gpt-6.2-sol"],
		auth: ["openai"],
	},
	{
		label: "a saved default with a global level",
		defaultProvider: "openai",
		defaultModelId: "gpt-6.2-sol",
		defaultThinkingLevel: "xhigh",
		available: ["openai/gpt-6.2-sol"],
		auth: ["openai"],
	},
	{
		label: "a per-model level on a scoped model beats the global",
		scoped: ["anthropic/claude-sonnet-4-5"],
		defaultThinkingLevel: "high",
		modelThinkingLevels: { "anthropic/claude-sonnet-4-5": "minimal" },
		available: ["anthropic/claude-sonnet-4-5"],
	},
	{
		label: "the table preference beats catalog order",
		available: ["groq/llama-3-70b", "anthropic/claude-opus-5-5"],
	},
	{
		label: "a known provider without its default falls back to the first",
		available: ["groq/llama-3-70b", "openai/gpt-6.1-mini"],
	},
	{ label: "the first available when nothing is preferred", available: ["custom/whatever"] },
];

/** `resolveTableId`: the catalog entry a recorded `provider/id` names. */
function lookup(reference) {
	const [provider, ...rest] = reference.split("/");
	const id = rest.join("/");
	const model = MODELS.find((entry) => entry.provider === provider && entry.id === id);
	return model ?? null;
}

const level = (name) => (name === undefined || name === null ? null : name);

export async function generate() {
	const RESOLVER = await import(
		`${REPOSITORY_ROOT}/packages/coding-agent/src/core/model-resolver.ts`
	);

	/**
	 * The catalog the original's functions take. The real one is `ModelRuntime`, which needs
	 * credentials and a provider table; these three functions read only `provider`, `id` and `name`
	 * from it, so the suite hands over plain objects with those fields. `usable` is the predicate the
	 * original also takes, which is why the same catalog answers differently per case.
	 */
	const models = MODELS.map((entry) => ({ ...entry, type: undefined }));

	const references = REFERENCE_CASES.map((testCase) => {
		const usable = new Set(testCase.usable ?? []);
		const result = RESOLVER.resolveModelReference(
			{
				text: testCase.text,
				provider: testCase.provider,
				thinkingSuffix: testCase.thinkingSuffix,
				fuzzy: testCase.fuzzy,
			},
			models,
			(provider) => usable.has(provider),
		);
		return {
			input: {
				text: testCase.text,
				provider: testCase.provider ?? null,
				thinkingSuffix: testCase.thinkingSuffix,
				fuzzy: testCase.fuzzy,
				usable: [...usable].sort(),
			},
			result: recordResult(result),
		};
	});

	const exact = [
		"claude-opus-5-5",
		"glm-5",
		"openrouter/glm-5",
		"CLAUDE-OPUS-5-5",
		"claude-opus-5-5:high",
		"bracketed-model[1m]",
		"nonexistent",
		"",
	].map((text) => ({
		text,
		model: identifier(RESOLVER.findExactModelReferenceMatch(text, models)),
	}));

	const scopes = SCOPE_CASES.map((patterns) => {
		const result = RESOLVER.resolveModelScopeFromModels(patterns, models);
		return {
			patterns,
			scopedModels: result.scopedModels.map((scoped) => ({
				model: identifier(scoped.model),
				thinkingLevel: scoped.thinkingLevel ?? null,
			})),
			diagnostics: result.diagnostics,
		};
	});

	const cli = CLI_CASES.map((testCase) => {
		const auth = new Set(testCase.auth ?? []);
		// `ModelRuntime` is the fourth argument in the original; only `getModels` and
		// `hasConfiguredAuth` are read, so the suite supplies a stand-in with those two members.
		const runtime = {
			getModels: () => (testCase.emptyCatalog ? [] : models),
			hasConfiguredAuth: (provider) => auth.has(provider),
		};
		const result = RESOLVER.resolveCliModel({
			cliProvider: testCase.cliProvider,
			cliModel: testCase.cliModel,
			cliThinking: testCase.cliThinking,
			inlineApiKey: testCase.inlineApiKey,
			modelRuntime: runtime,
		});
		return {
			label: testCase.label,
			input: {
				cliProvider: testCase.cliProvider ?? null,
				cliModel: testCase.cliModel ?? null,
				cliThinking: level(testCase.cliThinking),
				inlineApiKey: testCase.inlineApiKey === true,
				auth: [...auth].sort(),
				emptyCatalog: testCase.emptyCatalog === true,
			},
			model: identifier(result.model),
			thinkingLevel: result.thinkingLevel ?? null,
			warning: result.warning ?? null,
			error: result.error ?? null,
		};
	});

	const initial = await Promise.all(
		INITIAL_CASES.map(async (testCase) => {
			const auth = new Set(testCase.auth ?? []);
			const available = (testCase.available ?? []).map(lookup).filter(Boolean);
			const scopedModels = (testCase.scoped ?? []).map((reference) => {
				const [reference2, suffix] = reference.split(":");
				return {
					model: lookup(reference2),
					thinkingLevel: suffix ?? undefined,
				};
			});
			const runtime = {
				getAvailableSnapshot: () => available,
				getModel: (provider, id) =>
					available.find((model) => model.provider === provider && model.id === id) ??
					MODELS.find((model) => model.provider === provider && model.id === id),
				hasConfiguredAuth: (provider) => auth.has(provider),
			};
			const result = await RESOLVER.findInitialModel({
				scopedModels,
				isContinuing: testCase.isContinuing === true,
				defaultProvider: testCase.defaultProvider,
				defaultModelId: testCase.defaultModelId,
				defaultThinkingLevel: testCase.defaultThinkingLevel,
				modelThinkingLevels: testCase.modelThinkingLevels,
				modelRuntime: runtime,
			});
			return {
				label: testCase.label,
				input: {
					scoped: (testCase.scoped ?? []).map((reference) => reference),
					isContinuing: testCase.isContinuing === true,
					defaultProvider: testCase.defaultProvider ?? null,
					defaultModelId: testCase.defaultModelId ?? null,
					defaultThinkingLevel: level(testCase.defaultThinkingLevel),
					modelThinkingLevels: testCase.modelThinkingLevels ?? {},
					available: testCase.available ?? [],
					auth: [...auth].sort(),
				},
				model: identifier(result.model),
				thinkingLevel: result.thinkingLevel,
				fallbackMessage: result.fallbackMessage ?? null,
			};
		}),
	);

	return {
		// The catalog is recorded, because every expectation above is a `provider/id` into it: a port
		// has to build the same models to compare.
		catalog: CATALOG.map(([provider, id, name]) => ({ provider, id, name })),
		references,
		exact,
		scopes,
		cli,
		initial,
	};
}
