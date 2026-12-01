// Golden values for the built-in provider catalog: `packages/ai/src/providers/all.ts`.
//
// The Rust catalog is generated, so what a test has to prove is that the generation is faithful:
// that every provider the original constructs is there, with the auth, endpoint and api set it is
// constructed with, and that every model it serves resolves to the same numbers.
//
// Two shapes, for two different questions:
//
//   * `providers` - one row per provider, plus one row per model with only what a caller reads
//     (`type`, `id`, `contextWindow`, `maxTokens`, `cost`). Cheap enough for all 2,200-odd models,
//     and it is the list `--list-models` and `--model provider/id` are answered from.
//   * `samples` - the full model objects of the providers whose auth and api shape differ from each
//     other (anthropic, openai, openrouter, github-copilot, google-vertex, amazon-bedrock,
//     openai-codex, radius). The Rust test deserialises these and compares them field by field with
//     `PartialEq`, which is what makes an omitted `compat`, a dropped `inputLimits` or a rounded
//     price fail.
//
// Everything comes from the original: `builtinProviders()` for the construction, its getters for the
// models, `findEnvKeys` for the api-key variables, and each provider module's source for the two
// facts `createProvider` is not asked about directly (whether `api` was one object or a map, and
// which OAuth loader `lazyOAuth` names).

import { readFileSync } from "node:fs";

const ORIGINAL = "/home/malachi/pi";
const { builtinProviders, getAllBuiltinModels, getBuiltinModelDataGeneratedAt } = await import(
	`${ORIGINAL}/packages/ai/src/providers/all.ts`
);
const { findEnvKeys } = await import(`${ORIGINAL}/packages/ai/src/env-api-keys.ts`);

const ALL_SET = new Proxy({}, { has: () => true, get: () => "set" });

const SAMPLED = [
	"anthropic",
	"openai",
	"openrouter",
	"github-copilot",
	"google-vertex",
	"amazon-bedrock",
	"openai-codex",
	"radius",
];

const OAUTH_FLOWS = {
	loadAnthropicOAuth: "Anthropic",
	loadOpenAIChatGPTOAuth: "OpenAiChatGpt",
	loadOpenAICodexOAuth: "OpenAiCodex",
	loadGitHubCopilotOAuth: "GitHubCopilot",
	loadOpenRouterOAuth: "OpenRouter",
	loadKimiCodingOAuth: "KimiCoding",
	loadMetaOAuth: "Meta",
	loadXaiOAuth: "Xai",
	loadRadiusOAuth: "Radius",
};

function sourceOf(id) {
	return readFileSync(`${ORIGINAL}/packages/ai/src/providers/${id}.ts`, "utf8");
}

function oauthFlowOf(id) {
	const named = /load:\s*(?:\(\)\s*=>\s*)?(load\w*OAuth)/.exec(sourceOf(id))?.[1];
	return named ? OAUTH_FLOWS[named] : null;
}

function singleApiOf(id) {
	const api = /\bapi:\s*([^\s,]+)/.exec(sourceOf(id));
	return api ? !api[1].startsWith("{") : true;
}

function row(model) {
	return {
		type: model.type ?? "chat",
		id: model.id,
		contextWindow: model.contextWindow ?? null,
		maxTokens: model.maxTokens ?? null,
		cost: model.cost ?? null,
	};
}

const providers = [];
const samples = {};
for (const provider of builtinProviders()) {
	const all = getAllBuiltinModels(provider.id);
	providers.push({
		id: provider.id,
		name: provider.name,
		baseUrl: provider.baseUrl ?? null,
		headers: provider.headers ?? null,
		apiKeyName: provider.auth.apiKey?.name ?? null,
		envVars: findEnvKeys(provider.id, ALL_SET) ?? [],
		oauthName: provider.auth.oauth?.name ?? null,
		oauthSubscription: provider.auth.oauth?.isSubscription ?? false,
		oauthLoginLabel: provider.auth.oauth?.loginLabel ?? null,
		oauthFlow: oauthFlowOf(provider.id),
		apis: [...new Set(all.map((model) => model.api))].sort(),
		singleApi: singleApiOf(provider.id),
		chat: all.filter((model) => (model.type ?? "chat") === "chat").length,
		image: all.filter((model) => model.type === "image").length,
		classifier: all.filter((model) => model.type === "classifier").length,
		models: all.map(row),
	});
	if (SAMPLED.includes(provider.id)) samples[provider.id] = all;
}

export function generate() {
	return {
	generatedAt: getBuiltinModelDataGeneratedAt() ?? null,
	sampled: SAMPLED,
		providers,
		samples,
	};
}
