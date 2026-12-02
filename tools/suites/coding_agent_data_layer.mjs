// Golden values for the coding agent's data layer: `core/provider-composer.ts`,
// `core/virtual-models.ts`, `core/models-store.ts`, `core/auth-storage.ts`, `core/cache-stats.ts`
// and the registry facade's two policies.
//
// Every value here is produced by importing and driving the real TypeScript. What is recorded is the
// decision, not the machinery:
//
//   1. **`composeModelProvider`'s merge order**, over six shapes: a built-in alone, a `models.json`
//      overlay only, an extension registration only, both, both plus `modelOverrides`, and an
//      extension that only moves the endpoint. The comparisons are the composed provider's `name`,
//      `baseUrl`, model ids with their `baseUrl`/`api`/`name`/`reasoning`/`contextWindow`, and which
//      auth handlers exist with their names.
//   2. **`validateExtensionProvider`'s refusals** and `composeModelProvider`'s missing-auth refusal.
//   3. **`configuredRequestAuthStatus`** over eight key shapes, including the unconfigured one.
//   4. **`resolveConfiguredModelHeaders` / `resolveCompatibilityRequestConfig`**: the header merge
//      order over the three sources, and the `authHeader` flag.
//   5. **`createVirtualModel` and `withVirtualModels`**: the level map, the catalog rule that hides a
//      physical chat model, and a virtual-only provider's keyless auth name.
//   6. **`getBranchSelection` / `getVirtualModelState`** over branches with and without a virtual
//      `model_change`.
//   7. **`InMemoryCodingAgentModelsStore` / `FileModelsStore`**: read/write/delete, the copy-on-read
//      rule, and a pre-aborted call.
//   8. **`AuthStorage`**: a file round trip, the read-only view's validation, and the read-only
//      write refusal.
//   9. **`computeCacheWaste` / `collectCacheMisses` / `detectCacheMiss`** over recorded messages.
//
// Usage: node tools/gen-golden.mjs coding_agent_data_layer \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_data_layer.json

import { existsSync, mkdtempSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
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

export async function generate() {
	const SRC = `${REPOSITORY_ROOT}/packages/coding-agent/src/core`;
	const composer = await import(`${SRC}/provider-composer.ts`);
	const virtual = await import(`${SRC}/virtual-models.ts`);
	const stores = await import(`${SRC}/models-store.ts`);
	const auth = await import(`${SRC}/auth-storage.ts`);
	const cacheStats = await import(`${SRC}/cache-stats.ts`);
	const { ModelConfig } = await import(`${SRC}/model-config.ts`);

	/** A model entry, as a catalog states one. */
	function model(id, extra = {}) {
		return {
			id,
			name: extra.name ?? id.toUpperCase(),
			api: extra.api ?? "anthropic-messages",
			provider: extra.provider ?? "p",
			baseUrl: extra.baseUrl ?? "https://built.in/v1",
			input: ["text"],
			cost: { input: 1, output: 2, cacheRead: 0.1, cacheWrite: 0 },
			reasoning: extra.reasoning ?? false,
			contextWindow: extra.contextWindow ?? 200000,
			maxTokens: extra.maxTokens ?? 8192,
		};
	}

	/** A provider stub: a catalog, an auth record and two stream members. */
	function provider(id, models, auth = {}) {
		return {
			id,
			name: `${id} display`,
			baseUrl: `https://${id}.invalid/v1`,
			auth,
			getModels: () => models.filter((entry) => (entry.type ?? "chat") === "chat"),
			getAllModels: () => models,
			stream: () => {
				throw new Error("stream is not called by this suite");
			},
			streamSimple: () => {
				throw new Error("stream is not called by this suite");
			},
		};
	}

	/** A stub api-key handler, named and inert. */
	function apiKeyAuth(name) {
		return {
			name,
			resolve: async () => undefined,
			check: async () => undefined,
		};
	}

	/** An api-key handler that answers one key. */
	function resolvingApiKeyAuth(name, key) {
		return {
			name,
			resolve: async () => ({ auth: { apiKey: key }, source: "stub" }),
		};
	}

	/** A temp models.json holding `providers`, loaded through the real `ModelConfig`. */
	async function modelConfig(providers) {
		const dir = mkdtempSync(join(tmpdir(), "pi-datalayer-"));
		const path = join(dir, "models.json");
		writeFileSync(path, JSON.stringify({ providers }));
		return ModelConfig.load(path);
	}

	/** One composed provider, reduced to what a reader can compare. */
	function summarize(composed) {
		return {
			id: composed.id,
			name: composed.name,
			baseUrl: composed.baseUrl ?? null,
			apiKeyAuth: composed.auth.apiKey ? composed.auth.apiKey.name : null,
			oauthAuth: composed.auth.oauth ? composed.auth.oauth.name : null,
			models: composed.getModels().map((entry) => ({
				id: entry.id,
				name: entry.name,
				api: entry.api,
				baseUrl: entry.baseUrl,
				reasoning: entry.reasoning,
				contextWindow: entry.contextWindow,
			})),
			allModels: (composed.getAllModels?.() ?? []).map((entry) => `${entry.type ?? "chat"}:${entry.id}`),
		};
	}

	/** The composition cases, each named for what it proves. */
	const compositionCases = [];

	async function composeCase(name, { base, config = {}, extension }) {
		const modelConfigValue = await modelConfig(config);
		const composed = composer.composeModelProvider(base?.id ?? "p", base, modelConfigValue, extension);
		compositionCases.push({ name, provider: summarize(composed) });
	}

	const builtin = () =>
		provider("p", [model("alpha", { api: "anthropic-messages" }), model("beta", { api: "openai-completions" })], {
			apiKey: apiKeyAuth("Built-in key"),
		});

	await composeCase("builtin-alone", { base: builtin() });

	await composeCase("models-json-base-url-and-model", {
		base: builtin(),
		config: {
			p: { baseUrl: "https://override.invalid/v1", models: [{ id: "gamma", name: "Gamma" }] },
		},
	});

	await composeCase("models-json-compat-per-model", {
		base: builtin(),
		config: {
			p: { compat: { supportsDeveloperRole: true }, models: [{ id: "alpha", compat: { supportsReasoningEffort: true } }] },
		},
	});

	await composeCase("extension-models-replace-the-catalog", {
		base: builtin(),
		extension: {
			api: "anthropic-messages",
			baseUrl: "https://ext.invalid/v1",
			apiKey: "literal-key",
			models: [{ id: "delta", name: "Delta", api: "anthropic-messages", baseUrl: "https://ext.invalid/v1", input: ["text"], cost: { input: 1, output: 2, cacheRead: 0, cacheWrite: 0 }, reasoning: false, contextWindow: 1000, maxTokens: 100 }],
		},
	});

	await composeCase("extension-base-url-only-moves-every-model", {
		base: builtin(),
		extension: { api: "anthropic-messages", baseUrl: "https://moved.invalid/v1", apiKey: "literal-key" },
	});

	await composeCase("models-json-then-extension-then-override", {
		base: builtin(),
		config: {
			p: {
				baseUrl: "https://config.invalid/v1",
				models: [{ id: "alpha", name: "From file" }],
				modelOverrides: { beta: { name: "Overridden beta", contextWindow: 64000 } },
			},
		},
		extension: {
			api: "anthropic-messages",
			baseUrl: "https://ext.invalid/v1",
			apiKey: "literal-key",
		},
	});

	await composeCase("extension-oauth-only-provider-gets-no-api-key-handler", {
		base: undefined,
		extension: {
			oauth: {
				name: "Ext OAuth",
				login: async () => ({ access: "a", refresh: "r", expires: 0 }),
				refreshToken: async (credentials) => credentials,
				getApiKey: () => "oauth-key",
			},
		},
	});

	/** The refusal cases: what the composer throws, verbatim. */
	const refusalCases = [];
	async function refusalCase(name, { base, config = {}, extension, validateOnly = false }) {
		const modelConfigValue = await modelConfig(config);
		// A `models.json` that fails the schema never reaches the composer, so the schema's message is
		// recorded too: it is what a user actually sees.
		const configError = modelConfigValue.getError() ?? null;
		try {
			if (validateOnly) {
				composer.validateExtensionProvider(base?.id ?? "p", base, modelConfigValue.getProvider(base?.id ?? "p"), extension);
			} else {
				composer.composeModelProvider(base?.id ?? "p", base, modelConfigValue, extension);
			}
			refusalCases.push({ name, error: null, configError });
		} catch (error) {
			refusalCases.push({ name, error: error.message, configError });
		}
	}

	await refusalCase("streamSimple-without-api", {
		base: builtin(),
		extension: { streamSimple: () => {} },
		validateOnly: true,
	});
	await refusalCase("models-json-provider-states-nothing", { base: builtin(), config: { p: {} } });
	await refusalCase("models-json-oauth-without-base-url", {
		base: builtin(),
		config: { p: { oauth: "radius" } },
	});
	await refusalCase("model-without-api", {
		base: undefined,
		config: { p: { baseUrl: "https://x/v1", models: [{ id: "m" }] } },
		extension: undefined,
	});
	await refusalCase("model-without-base-url", {
		base: undefined,
		config: { p: { models: [{ id: "m", api: "anthropic-messages" }] } },
	});
	// A non-positive window never reaches the composer through `models.json`: the schema's
	// `exclusiveMinimum: 0` refuses the file first, and the recorded `configError` is that message.
	await refusalCase("non-positive-context-window", {
		base: builtin(),
		config: { p: { models: [{ id: "m", contextWindow: 0 }] } },
	});
	// A provider with no handler and no configured key still gets an api-key handler, whose resolve
	// answers undefined: only an OAuth flow suppresses it. Named for what it establishes.
	await refusalCase("api-key-handler-with-nothing-to-resolve", {
		base: provider("p", [model("alpha")]),
		config: { p: { baseUrl: "https://x/v1" } },
	});

	/** `configuredRequestAuthStatus` over the key shapes. */
	const configuredAuthStatusCases = [
		{ name: "literal", config: { p: { apiKey: "sk-literal" } } },
		{ name: "command", config: { p: { apiKey: "!op read op://x" } } },
		{ name: "template-set", config: { p: { apiKey: "$PI_DATA_LAYER_SET" } }, env: { PI_DATA_LAYER_SET: "1" } },
		{ name: "template-unset", config: { p: { apiKey: "$PI_DATA_LAYER_MISSING" } } },
		{ name: "extension-wins", config: { p: { apiKey: "sk-config" } }, extension: { apiKey: "sk-ext" } },
		{ name: "extension-only", extension: { apiKey: "sk-ext" } },
		{ name: "absent", config: {} },
	];

	for (const name of ["PI_DATA_LAYER_SET"]) delete process.env[name];
	for (const entry of configuredAuthStatusCases) {
		for (const [key, value] of Object.entries(entry.env ?? {})) process.env[key] = value;
		entry.status = composer.configuredRequestAuthStatus(entry.config?.p, entry.extension) ?? null;
		delete entry.env;
	}
	for (const name of ["PI_DATA_LAYER_SET"]) delete process.env[name];

	/** Header resolution over the three sources. */
	const headerCases = [];
	{
		const config = {
			headers: { "x-config": "c", "x-shared": "from-config" },
			models: [{ id: "alpha", headers: { "x-model": "m", "x-shared": "from-model" } }],
			modelOverrides: { alpha: { headers: { "x-override": "o" } } },
		};
		const extension = {
			headers: { "x-extension": "e", "x-shared": "from-extension" },
			models: [{ id: "alpha", headers: { "x-extension-model": "em" } }],
		};
		const target = model("alpha");
		headerCases.push({
			name: "three-sources",
			headers: composer.resolveConfiguredModelHeaders(target, config, extension) ?? null,
			compatibility: (() => {
				const value = composer.resolveCompatibilityRequestConfig(target, config, extension);
				return { headers: value.headers ?? null, authHeader: value.authHeader };
			})(),
		});
		headerCases.push({
			name: "auth-header-flag",
			headers: null,
			compatibility: (() => {
				const value = composer.resolveCompatibilityRequestConfig(target, { authHeader: true }, undefined);
				return { headers: value.headers ?? null, authHeader: value.authHeader };
			})(),
		});
		// A provider-level `headers` block is **not** a model's headers: `rawModelHeaders` reads only
		// `modelOverrides[id].headers`, a `models` definition's headers and an extension definition's,
		// so this resolves to nothing rather than to the block.
		headerCases.push({
			name: "provider-headers-are-not-model-headers",
			headers: composer.resolveConfiguredModelHeaders(target, { headers: { "x-provider": "p" } }, undefined) ?? null,
			compatibility: (() => {
				const value = composer.resolveCompatibilityRequestConfig(target, { headers: { "x-provider": "p" } }, undefined);
				return { headers: value.headers ?? null, authHeader: value.authHeader };
			})(),
		});
		// An unresolvable model-level header throws, and the message names the model and the variable.
		headerCases.push({
			name: "unresolvable-model-header",
			headers: null,
			error: (() => {
				try {
					composer.resolveConfiguredModelHeaders(
						target,
						{ models: [{ id: "alpha", headers: { "x-missing": "$PI_DATA_LAYER_MISSING" } }] },
						undefined,
					);
					return null;
				} catch (error) {
					return error.message;
				}
			})(),
			compatibility: null,
		});
	}

	/** Virtual models: the catalog entry and the composition. */
	const virtualCases = [];
	{
		const definition = {
			provider: "p",
			id: "v",
			name: "Virtual",
			thinkingLevels: ["low", "high"],
			contextWindow: 200000,
			maxTokens: 8000,
		};
		const entry = virtual.createVirtualModel(definition);
		virtualCases.push({
			name: "create",
			model: {
				id: entry.id,
				name: entry.name,
				api: entry.api,
				provider: entry.provider,
				baseUrl: entry.baseUrl,
				reasoning: entry.reasoning,
				thinkingLevelMap: entry.thinkingLevelMap,
				input: entry.input,
				contextWindow: entry.contextWindow,
				maxTokens: entry.maxTokens,
			},
		});
		const defaults = virtual.createVirtualModel({ provider: "p", id: "v2", name: "V2" });
		virtualCases.push({
			name: "create-defaults",
			model: {
				reasoning: defaults.reasoning,
				thinkingLevelMap: defaults.thinkingLevelMap,
				input: defaults.input,
				contextWindow: defaults.contextWindow,
				maxTokens: defaults.maxTokens,
			},
		});

		const base = provider("p", [model("alpha"), model("v", { name: "Physical V" }), { ...model("img"), type: "image", api: "openai-images", output: ["image"] }], {
			apiKey: apiKeyAuth("Built-in key"),
		});
		const composed = virtual.withVirtualModels("p", base, [entry]);
		virtualCases.push({
			name: "hides-a-physical-chat-model",
			models: composed.getModels().map((model) => model.id),
			allModels: composed.getAllModels().map((model) => `${model.type ?? "chat"}:${model.id}`),
		});
		const virtualOnly = virtual.withVirtualModels("lonely", undefined, [entry]);
		virtualCases.push({
			name: "virtual-only-provider",
			id: virtualOnly.id,
			name: virtualOnly.name,
			apiKeyName: virtualOnly.auth.apiKey.name,
			models: virtualOnly.getModels().map((model) => model.id),
			streamError: await (async () => {
				const stream = virtualOnly.stream(entry, { messages: [] }, undefined);
				const result = await stream.result();
				return result.errorMessage ?? null;
			})(),
		});
	}

	/** Branch selection and router state. */
	const branchCases = [];
	{
		const getModel = (providerId, modelId) =>
			modelId === "v" ? { ...model("v"), api: virtual.VIRTUAL_MODEL_API, provider: providerId } : model(modelId, { provider: providerId });
		const assistant = (modelId, api = "anthropic-messages") => ({
			role: "assistant",
			content: [],
			api,
			provider: "p",
			model: modelId,
			usage: { input: 1, output: 1, cacheRead: 0, cacheWrite: 0, totalTokens: 2, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } },
			stopReason: "end_turn",
			timestamp: 1,
		});
		const change = (provider, modelId) => ({ type: "model_change", id: `c-${modelId}`, timestamp: "2026-01-01T00:00:00Z", provider, modelId });
		const message = (entry) => ({ type: "message", id: `m-${entry.model}`, timestamp: "2026-01-01T00:00:00Z", message: entry });

		branchCases.push({
			name: "virtual-change-holds",
			selection: virtual.getBranchSelection([change("p", "v"), message(assistant("alpha"))], getModel) ?? null,
		});
		branchCases.push({
			name: "physical-response-wins",
			selection: virtual.getBranchSelection([change("p", "alpha"), message(assistant("alpha"))], getModel) ?? null,
		});
		branchCases.push({
			name: "unregistered-virtual-falls-back",
			selection:
				virtual.getBranchSelection([change("p", "gone"), message(assistant("alpha"))], () => undefined) ?? null,
		});
		branchCases.push({
			name: "virtual-response-is-skipped",
			selection:
				virtual.getBranchSelection([change("p", "v"), message(assistant("v", virtual.VIRTUAL_MODEL_API))], getModel) ??
				null,
		});
		branchCases.push({ name: "empty-branch", selection: virtual.getBranchSelection([], getModel) ?? null });

		const stateEntry = {
			type: "custom",
			id: "s1",
			customType: virtual.VIRTUAL_MODEL_STATE_ENTRY,
			data: { provider: "p", modelId: "v", state: { step: 2 } },
		};
		branchCases.push({
			name: "router-state",
			state: virtual.getVirtualModelState([stateEntry], "p", "v") ?? null,
		});
		branchCases.push({
			name: "router-state-miss",
			state: virtual.getVirtualModelState([stateEntry], "p", "other") ?? null,
		});
	}

	/** The in-memory catalog store, and the file one. */
	const storeCases = [];
	{
		const store = new stores.InMemoryCodingAgentModelsStore();
		await store.write("p", { models: [model("a")], lastModified: 10, checkedAt: 11, etag: '"v1"' });
		const read = await store.read("p");
		read.models.push(model("injected"));
		storeCases.push({
			name: "in-memory",
			read: { models: read.models.map((entry) => entry.id), lastModified: read.lastModified, checkedAt: read.checkedAt, etag: read.etag },
			reread: (await store.read("p")).models.map((entry) => entry.id),
			missing: (await store.read("nope")) ?? null,
		});
		await store.delete("p");
		storeCases.push({ name: "after-delete", read: (await store.read("p")) ?? null });
		const aborted = new AbortController();
		aborted.abort();
		storeCases.push({
			name: "aborted",
			error: await store.read("p", { signal: aborted.signal }).then(
				() => null,
				(error) => (error.name === "AbortError" ? "aborted" : error.message),
			),
		});

		const dir = mkdtempSync(join(tmpdir(), "pi-models-store-"));
		const path = join(dir, "models-store.json");
		const fileStore = new stores.FileModelsStore(path);
		await fileStore.write("p", { models: [model("a")], lastModified: 10, checkedAt: 11, etag: '"v1"' });
		const fileRead = await fileStore.read("p");
		storeCases.push({
			name: "file",
			read: { models: fileRead.models.map((entry) => entry.id), lastModified: fileRead.lastModified, etag: fileRead.etag },
			text: JSON.parse(readFileSync(path, "utf-8")),
		});
		await fileStore.delete("p");
		storeCases.push({ name: "file-after-delete", read: (await fileStore.read("p")) ?? null, text: JSON.parse(readFileSync(path, "utf-8")) });
	}

	/** `AuthStorage`, the read-only view, and the one-off read. */
	const authCases = [];
	{
		const dir = mkdtempSync(join(tmpdir(), "pi-auth-storage-"));
		const path = join(dir, "auth.json");
		const store = auth.AuthStorage.create(path);
		await store.modify("p", async () => ({ type: "api_key", key: "sk-one" }));
		authCases.push({ name: "modify-writes", text: JSON.parse(readFileSync(path, "utf-8")), read: await store.read("p") });
		authCases.push({ name: "list", list: await store.list() });
		await store.delete("p");
		authCases.push({ name: "delete", text: JSON.parse(readFileSync(path, "utf-8")), read: (await store.read("p")) ?? null });

		// A key that is a command is returned as written by `list` and resolved by `read`.
		writeFileSync(path, JSON.stringify({ p: { type: "api_key", key: "!echo resolved-key" } }));
		const commandStore = auth.AuthStorage.create(path);
		authCases.push({
			name: "command-key",
			list: await commandStore.list(),
			read: await commandStore.read("p"),
		});

		const inMemory = auth.AuthStorage.inMemory({ p: { type: "api_key", key: "sk-memory" } });
		authCases.push({ name: "in-memory", read: await inMemory.read("p"), list: await inMemory.list() });

		const readOnly = new auth.ReadOnlyAuthStorage(path);
		authCases.push({
			name: "read-only",
			read: await readOnly.read("p"),
			list: await readOnly.list(),
			write: await readOnly.modify("p", async () => undefined).then(
				() => null,
				(error) => error.message,
			),
		});

		const bad = join(dir, "bad.json");
		writeFileSync(bad, JSON.stringify({ p: { type: "api_key", key: 1 } }));
		authCases.push({
			name: "read-only-invalid",
			error: await new auth.ReadOnlyAuthStorage(bad).read("p").then(
				() => null,
				(error) => error.message,
			),
		});
		// `readStoredCredential` is one JSON parse with no validation, so it answers whatever the file
		// holds - here an api-key entry whose `key` is a number, which the port cannot express and
		// answers `None` for.
		authCases.push({ name: "one-off-read-unvalidated", value: auth.readStoredCredential("p", bad) ?? null });
		const good = join(dir, "good.json");
		writeFileSync(good, JSON.stringify({ p: { type: "api_key", key: "!echo resolved-key" } }));
		authCases.push({
			name: "one-off-read",
			value: auth.readStoredCredential("p", good) ?? null,
			missing: auth.readStoredCredential("absent", good) ?? null,
			absentFile: auth.readStoredCredential("p", join(dir, "nope.json")) ?? null,
		});
	}

	/** Cache waste, over recorded messages. */
	const cacheCases = [];
	{
		const usageBlock = (input, cacheRead, cacheWrite) => ({
			input,
			output: 0,
			cacheRead,
			cacheWrite,
			totalTokens: input + cacheRead + cacheWrite,
			cost: { input: input / 1_000_000, output: 0, cacheRead: cacheRead / 10_000_000, cacheWrite: cacheWrite / 1_000_000, total: 0 },
		});
		const assistantMessage = (modelId, usage, timestamp) => ({
			role: "assistant",
			content: [],
			api: "anthropic-messages",
			provider: "p",
			model: modelId,
			usage,
			stopReason: "end_turn",
			timestamp,
		});
		const entryOf = (message) => ({ type: "message", id: `m-${message.timestamp}`, timestamp: "2026-01-01T00:00:00Z", message });
		const prices = {
			getModel: (providerId, modelId) =>
				providerId === "p" && modelId === "m" ? { cost: { cacheRead: 0.1 } } : undefined,
		};

		const scenarios = {
			"first-turn-is-not-a-miss": [entryOf(assistantMessage("m", usageBlock(2000, 0, 0), 0))],
			"below-the-noise-floor": [
				entryOf(assistantMessage("m", usageBlock(1000, 4000, 0), 0)),
				entryOf(assistantMessage("m", usageBlock(900, 4100, 0), 1000)),
			],
			"a-counted-miss": [
				entryOf(assistantMessage("m", usageBlock(1000, 4000, 0), 0)),
				entryOf(assistantMessage("m", usageBlock(5000, 1000, 0), 60000)),
			],
			"a-provider-without-caching": [
				entryOf(assistantMessage("m", usageBlock(3000, 0, 0), 0)),
				entryOf(assistantMessage("m", usageBlock(3000, 0, 0), 1)),
			],
			"a-total-miss-after-activity": [
				entryOf(assistantMessage("m", usageBlock(1000, 10000, 0), 0)),
				entryOf(assistantMessage("m", usageBlock(9000, 0, 0), 1)),
			],
			"a-compaction-resets": [
				entryOf(assistantMessage("m", usageBlock(1000, 10000, 0), 0)),
				{ type: "compaction", id: "c1", timestamp: "2026-01-01T00:00:00Z", summary: "s" },
				entryOf(assistantMessage("m", usageBlock(9000, 0, 0), 1)),
			],
			"a-model-switch-counts": [
				entryOf(assistantMessage("m", usageBlock(1000, 10000, 0), 0)),
				entryOf(assistantMessage("other", usageBlock(9000, 0, 0), 1)),
			],
			"a-warmer-seeds": [
				{
					type: "usage",
					id: "u1",
					timestamp: "2026-01-01T00:00:00Z",
					kind: "cache_warm",
					provider: "p",
					model: "m",
					usage: usageBlock(1000, 10000, 0),
				},
				entryOf(assistantMessage("m", usageBlock(9000, 0, 0), 1)),
			],
		};
		for (const [name, entries] of Object.entries(scenarios)) {
			const totals = cacheStats.computeCacheWaste(entries, prices);
			const misses = cacheStats.collectCacheMisses(entries, prices);
			cacheCases.push({
				name,
				totals: { missedTokens: totals.missedTokens, missedCost: totals.missedCost, missCount: totals.missCount },
				misses: [...misses.values()].map((miss) => ({
					missedTokens: miss.missedTokens,
					missedCost: miss.missedCost,
					idleMs: miss.idleMs,
					modelChanged: miss.modelChanged,
				})),
			});
		}

		// The just-completed case: the branch has no entry for the message yet.
		const pending = entryOf(assistantMessage("m", usageBlock(5000, 1000, 0), 60000)).message;
		const before = [entryOf(assistantMessage("m", usageBlock(1000, 4000, 0), 0))];
		const detected = cacheStats.detectCacheMiss(before, pending, prices);
		cacheCases.push({
			name: "detect-on-a-pending-message",
			detected: detected
				? {
						missedTokens: detected.missedTokens,
						missedCost: detected.missedCost,
						idleMs: detected.idleMs,
						modelChanged: detected.modelChanged,
					}
				: null,
		});
	}

	return {
		composition: compositionCases,
		refusals: refusalCases,
		configuredAuthStatus: configuredAuthStatusCases,
		headers: headerCases,
		virtual: virtualCases,
		branch: branchCases,
		stores: storeCases,
		auth: authCases,
		cache: cacheCases,
	};
}
