// Generates pi-ai's built-in provider catalog from the original's generated data.
//
// `packages/ai/src/providers/all.ts` builds 43 providers from `providers/*.ts` (auth, base URL,
// which api serves the models) over the model data in `providers/data/*.json`. That data is itself
// generated (by `catalog/generate.ts`) from live provider catalogs, so the only honest way to have
// the same catalog is to read the original's modules and record what they produce.
//
// What this writes:
//
//   crates/dpi-ai/src/providers_data/<id>.json   one provider's models, in `getAllBuiltinModels` order
//   crates/dpi-ai/src/providers_all_generated.rs the provider table, by `builtinProviders()` order
//
// The table carries everything `createProvider` is called with: id, name, base URL, header defaults,
// api-key auth (its display name and the environment variables `env-api-keys.ts` maps to it), the
// OAuth flow when the provider has one, and the api ids its models are served by. The model objects
// stay JSON: `pi-ai-core`'s `Model`/`ImageModel`/`ClassifierModel` are the same shapes, so a verbatim
// copy deserialises without a second, lossy transcription. `cargo test -p pi-ai` parses every file.
//
// Three provider auth flows are not `envApiKeyAuth`: Anthropic (an auth token travels as a header,
// not a key), Amazon Bedrock and Google Vertex (ambient credential chains). `AUTH` below names them
// by id; the Rust side implements those three resolves.
//
// Usage: node tools/gen-provider-catalog.mjs [--check]
//
// `--check` compares what would be written with what is on disk and exits non-zero on a difference,
// which is what `tools/check-generated.sh` runs.

import { execFileSync } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";

const ORIGINAL = "/home/malachi/pi";
const REPO = join(dirname(new URL(import.meta.url).pathname), "..");
const DATA_DIR = join(REPO, "crates/dpi-ai/src/providers_data");
const TABLE = join(REPO, "crates/dpi-ai/src/providers_all_generated.rs");

const { builtinProviders, getAllBuiltinModels, getBuiltinModelDataGeneratedAt } = await import(
	`${ORIGINAL}/packages/ai/src/providers/all.ts`
);
const { findEnvKeys } = await import(`${ORIGINAL}/packages/ai/src/env-api-keys.ts`);

/** Every name set, so `findEnvKeys` reports a provider's variables without the environment agreeing. */
const ALL_SET = new Proxy({}, { has: () => true, get: () => "set" });

/** The api-key auth flows that are not `envApiKeyAuth`, by the provider that uses them. */
const SPECIAL_AUTH = {
	anthropic: "AnthropicApiKey",
	"amazon-bedrock": "Bedrock",
	"google-vertex": "Vertex",
};

/** `load: loadXxxOAuth` in a provider module, mapped to the flow the Rust side constructs. */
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

/** Whether `createProvider` was given one api object rather than a map keyed by api. */
function singleApiOf(id) {
	const source = readFileSync(join(ORIGINAL, `packages/ai/src/providers/${id}.ts`), "utf8");
	const api = /\bapi:\s*([^\s,]+)/.exec(source);
	if (!api) {
		// `radius` assembles its streams by hand and has no `api` member; `typesafe` has classifiers only.
		return true;
	}
	return !api[1].startsWith("{");
}

/** The OAuth flow a provider module names in its `lazyOAuth({ load })`, read from its source. */
function oauthFlowOf(id) {
	const source = readFileSync(join(ORIGINAL, `packages/ai/src/providers/${id}.ts`), "utf8");
	const named = /load:\s*(?:\(\)\s*=>\s*)?(load\w*OAuth)/.exec(source)?.[1];
	if (named === "loadRadiusOAuth") return { flow: "Radius", gateway: "https://radius.pi.dev" };
	if (!named) return undefined;
	const flow = OAUTH_FLOWS[named];
	if (!flow) throw new Error(`unmapped OAuth loader ${named} in providers/${id}.ts`);
	return { flow };
}

/** A Rust string literal for `value`. */
function rustString(value) {
	return JSON.stringify(value).replace(/\u2028/g, "\\u2028").replace(/\u2029/g, "\\u2029");
}

/** A Rust slice literal of strings. */
function rustStrings(values) {
	return `&[${values.map(rustString).join(", ")}]`;
}

/** A Rust `Option<&str>` literal. */
function rustOption(value) {
	return value === undefined || value === null ? "None" : `Some(${rustString(value)})`;
}

/** One provider's `ProviderSpec` literal. */
function providerEntry(provider, modelsJson) {
	const envVars = findEnvKeys(provider.id, ALL_SET) ?? [];
	const apiKeyName = provider.auth.apiKey?.name;
	const auth = !provider.auth.apiKey
		? "AuthSpec::None"
		: SPECIAL_AUTH[provider.id]
			? `AuthSpec::${SPECIAL_AUTH[provider.id]}`
			: `AuthSpec::EnvApiKey { name: ${rustString(apiKeyName)} }`;
	const oauth = oauthFlowOf(provider.id);
	const oauthSpec = !provider.auth.oauth
		? "None"
		: `Some(OAuthSpec { flow: OAuthFlow::${oauth.flow}, name: ${rustString(provider.auth.oauth.name)}, is_subscription: ${
				provider.auth.oauth.isSubscription === true
			}, login_label: ${rustOption(provider.auth.oauth.loginLabel)}, gateway: ${rustOption(oauth.gateway)} })`;
	const headers = Object.entries(provider.headers ?? {});
	const apis = [...new Set(getAllBuiltinModels(provider.id).map((model) => model.api))].sort();
	return `    ProviderSpec {
        id: ${rustString(provider.id)},
        name: ${rustString(provider.name)},
        base_url: ${rustOption(provider.baseUrl)},
        headers: ${
					headers.length === 0
						? "&[]"
						: `&[${headers.map(([name, value]) => `(${rustString(name)}, ${rustString(value)})`).join(", ")}]`
				},
        env_vars: ${rustStrings(envVars)},
        auth: ${auth},
        oauth: ${oauthSpec},
        apis: ${rustStrings(apis)},
        single_api: ${singleApiOf(provider.id)},
        models_json: include_str!(${rustString(`providers_data/${modelsJson}`)}),
    },`;
}

const providers = builtinProviders();
const files = new Map();
for (const provider of providers) {
	files.set(`${provider.id}.json`, `${JSON.stringify(getAllBuiltinModels(provider.id))}\n`);
}

const table = `// @generated by tools/gen-provider-catalog.mjs. Do not edit by hand.
//
// The built-in provider table, from \`packages/ai/src/providers/all.ts\`: one entry per provider in
// \`builtinProviders()\` order, carrying what \`createProvider\` is called with. The models are the
// original's own objects (\`getAllBuiltinModels\`), copied as JSON because \`pi-ai-core\`'s model types
// are the same shapes; \`crate::providers_all\` parses each file once.
//
// Regenerate with \`node tools/gen-provider-catalog.mjs\`.

use crate::providers_all::{AuthSpec, OAuthFlow, OAuthSpec, ProviderSpec};

/// \`getBuiltinModelDataGeneratedAt\`: when the original's catalog data was generated, in epoch
/// milliseconds.
pub const MODEL_DATA_GENERATED_AT: f64 = ${getBuiltinModelDataGeneratedAt()}.0;

/// Every built-in provider, in \`builtinProviders()\` order.
pub static PROVIDERS: &[ProviderSpec] = &[
${providers.map((provider) => providerEntry(provider, `${provider.id}.json`)).join("\n")}
];
`;

// Through rustfmt so regenerating is a byte-for-byte no-op against the committed table.
const formatted = execFileSync("rustfmt", ["--edition", "2024", "--emit", "stdout"], {
	input: table,
	encoding: "utf8",
});

const outputs = new Map([[TABLE, formatted]]);
for (const [name, text] of files) outputs.set(join(DATA_DIR, name), text);

if (process.argv.includes("--check")) {
	let drifted = 0;
	for (const [path, text] of outputs) {
		let current;
		try {
			current = readFileSync(path, "utf8");
		} catch {
			current = undefined;
		}
		if (current !== text) {
			console.error(`DRIFT ${path}`);
			drifted++;
		}
	}
	if (drifted > 0) {
		console.error(`${drifted} generated file(s) differ; run: node tools/gen-provider-catalog.mjs`);
		process.exit(1);
	}
	console.error(
		`ok: ${providers.length} providers, ${files.size} data files match node tools/gen-provider-catalog.mjs`,
	);
} else {
	mkdirSync(DATA_DIR, { recursive: true });
	for (const [path, text] of outputs) writeFileSync(path, text);
	console.error(`wrote ${outputs.size} files for ${providers.length} providers`);
}
