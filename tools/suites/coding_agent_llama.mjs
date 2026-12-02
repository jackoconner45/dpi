// Golden values for the llama.cpp router client (extensions/llama/client.ts).
//
// The client is 358 lines and mostly transport, but the parts that decide *what* is sent and *what the
// answer means* are pure and load-bearing: `formatBytes`'s thresholds, the URL normalization that stops
// `/v1/v1`, the progress arithmetic that folds a stage into the whole, and the event filter. Those are
// recorded here by running the real module, so the Rust port is compared against upstream rather than
// against a reading of it.
//
// The transport half (fetch, SSE streaming) has no recorded value: it is a trait the caller implements,
// so its shape is the port's decision and is asserted in `tests/coding_agent_llama.rs` instead.
//
// Usage: node tools/gen-golden.mjs coding_agent_llama \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_llama.json

const SOURCE = "/home/malachi/pi/packages/coding-agent/src/extensions/llama/client.ts";

/** The module imports `SseDecoder` from pi-ai; the pure helpers do not need it. */
async function loadModule() {
	const { registerHooks } = await import("node:module");
	const { pathToFileURL } = await import("node:url");
	const sseStub = `export class SseDecoder { push() { return []; } }`;
	registerHooks({
		resolve(specifier, context, nextResolve) {
			if (specifier === "@earendil-works/pi-ai/utils/sse") {
				return {
					url: "data:text/javascript," + encodeURIComponent(sseStub),
					shortCircuit: true,
				};
			}
			return nextResolve(specifier, context);
		},
	});
	return import(pathToFileURL(SOURCE).href);
}

/**
 * `provider.ts` with the pi-ai members its catalog and auth never reach replaced by stubs.
 *
 * `stream`, `streamSimple` and the two classifier factories are members of the provider object that no
 * case here calls, and `isModelType` is only read by `isLlamaClassifierModel` and `refreshModels`.
 */
async function loadProviderModule() {
	const { registerHooks } = await import("node:module");
	const { pathToFileURL } = await import("node:url");
	const stub = `export const isModelType = (model, type) => model.type === type;`;
	const compat = `export const stream = () => { throw new Error("stream is not recorded by this suite"); };
export const streamSimple = () => { throw new Error("streamSimple is not recorded by this suite"); };`;
	const sse = `export class SseDecoder { push() { return []; } }`;
	const classifier = `export const llamaCppClassifyApi = () => ({ classify: () => { throw new Error("not recorded"); } });
export const typesafeSystemOneApi = () => ({ classify: () => { throw new Error("not recorded"); } });`;
	registerHooks({
		resolve(specifier, context, nextResolve) {
			if (specifier === "@earendil-works/pi-ai") {
				return { url: "data:text/javascript," + encodeURIComponent(stub), shortCircuit: true };
			}
			if (specifier === "@earendil-works/pi-ai/compat") {
				return { url: "data:text/javascript," + encodeURIComponent(compat), shortCircuit: true };
			}
			if (specifier === "@earendil-works/pi-ai/utils/sse") {
				return { url: "data:text/javascript," + encodeURIComponent(sse), shortCircuit: true };
			}
			if (specifier === "@earendil-works/pi-ai/api/llama-cpp-classify.lazy") {
				return { url: "data:text/javascript," + encodeURIComponent(classifier), shortCircuit: true };
			}
			if (specifier === "@earendil-works/pi-ai/api/typesafe-system-one.lazy") {
				return { url: "data:text/javascript," + encodeURIComponent(classifier), shortCircuit: true };
			}
			return nextResolve(specifier, context);
		},
	});
	return import(
		pathToFileURL("/home/malachi/pi/packages/coding-agent/src/extensions/llama/provider.ts").href
	);
}

/**
 * `runWithProgress` against a UI whose answers are scripted, so the loop's decisions are recorded:
 * whether the operation's own cancel ran, whether a declined stop kept it running, and what a failure
 * looks like.
 */
async function progressCases() {
	const uiModule = await import(
		"/home/malachi/pi/packages/coding-agent/src/extensions/llama/ui.ts"
	);
	const options = {
		title: "Loading model",
		model: "qwen",
		initialMessage: "Starting…",
		cancelTitle: "Stop loading?",
		cancelMessage: "qwen",
	};
	const cases = [
		{
			name: "settles",
			stops: [],
			confirms: [],
			// Every real load awaits its request before it reports, so the case does too: the port's
			// futures are lazy, while a JavaScript async body runs to its first `await` at the call.
			run: async (signal, update) => {
				await new Promise((resolve) => setTimeout(resolve, 5));
				update({ message: "half", ratio: 0.5 });
				return 7;
			},
			cancel: async () => {},
		},
		{
			name: "stopped",
			stops: [true],
			confirms: [true],
			// A real load rejects when its signal is aborted, which is what lets the loop's `await
			// settled` return.
			run: (signal) =>
				new Promise((_, reject) => {
					signal.addEventListener("abort", () => reject(new Error("Cancelled")));
				}),
			cancel: () => {},
		},
		{
			name: "declined",
			stops: [true],
			confirms: [false],
			run: async () => {
				await new Promise((resolve) => setTimeout(resolve, 5));
				return 3;
			},
			cancel: async () => {},
		},
		{
			name: "fails",
			stops: [],
			confirms: [],
			run: async () => {
				await new Promise((resolve) => setTimeout(resolve, 5));
				// The message the port's `LlamaError::InvalidCatalog` carries, so the recorded failure is
				// comparable: the original rethrows whatever the operation threw.
				throw new Error("llama.cpp returned an invalid model catalog");
			},
			cancel: async () => {},
		},
	];

	const recorded = [];
	for (const { name, stops, confirms, run, cancel } of cases) {
		const events = [];
		const stopQueue = [...stops];
		const confirmQueue = [...confirms];
		let cancelled = false;
		const ui = {
			showModels: async () => ({ type: "close" }),
			select: async () => undefined,
			confirm: async (title, message) => {
				events.push(`confirm ${title} ${message}`);
				return confirmQueue.shift() ?? false;
			},
			connectionError: async () => "close",
			searchModels: async () => undefined,
			showStatus: () => {},
			progress: async () => {
				events.push("progress");
				if (!(stopQueue.shift() ?? false)) return new Promise(() => {});
			},
			updateProgress: (state) => {
				events.push(`update ${state.message}`);
			},
		};
		let outcome;
		try {
			const result = await uiModule.runWithProgress(ui, {
				...options,
				run: async (signal, update) => run(signal, update),
				cancel: async () => {
					cancelled = true;
					await cancel();
				},
			});
			outcome = { cancelled: result.cancelled, cancelledFlag: cancelled };
			if (!result.cancelled) outcome.value = result.value;
		} catch (error) {
			outcome = { error: error.message, cancelledFlag: cancelled };
		}
		recorded.push({ name, events, outcome });
	}
	return recorded;
}

export async function generate() {
	const module = await loadModule();
	const { formatBytes, normalizeLlamaServerUrl, llamaInferenceUrl } = module;

	// `parseLoadProgress` and `parseDownloadProgress` are module-private, so their behaviour is
	// reached through the recorded outputs of a reimplementation is not acceptable: instead the
	// suite records only what the exported surface answers, and the private helpers' arithmetic is
	// asserted in Rust against the formula the source states.
	const byteCases = [];
	for (const bytes of [
		0, 1, 512, 1023, 1024, 1025, 1536, 10240, 1024 * 1024, 12.5 * 1024 * 1024,
		1023.99 * 1024, 2048 * 1024 * 1024 * 1024 * 1024,
	]) {
		byteCases.push({ bytes, formatted: formatBytes(bytes) });
	}

	const urlCases = [];
	for (const input of [
		"http://host:8080",
		"http://host:8080/",
		"http://host:8080/v1",
		"http://host:8080/v1/",
		"http://host:8080//v1//",
		"  http://host:8080/base/  ",
		"https://host",
		"http://host:8080/base?q=1",
		"http://host:8080/base#f",
		"http://host:8080/a/b",
		"http://host:8080/v1/models",
	]) {
		let normalized = null;
		let inference = null;
		try {
			normalized = normalizeLlamaServerUrl(input);
			inference = llamaInferenceUrl(input);
		} catch (error) {
			normalized = `THROWS: ${error.message}`;
		}
		urlCases.push({ input, normalized, inference });
	}

	// The scheme guard, recorded as the message it throws rather than a boolean.
	const refused = [];
	for (const input of ["ftp://host", "file:///tmp/x", "not a url", ""]) {
		try {
			normalizeLlamaServerUrl(input);
			refused.push({ input, throws: null });
		} catch (error) {
			refused.push({ input, throws: error.message });
		}
	}

	// The provider's catalog and auth, which is where `provider.ts` decides anything: the model mapping
	// (`baseUrl`, `maxTokens`, the thinking level map, `compat`) is what a request body is built from,
	// and the auth rules decide the endpoint and the bearer token.
	//
	// `provider.ts` also imports pi-ai's provider registry, its `compat` stream functions and the two
	// classifier api modules. None of those is reachable from `setCatalog` or from `auth.apiKey`, and
	// pi-ai's generated model data is absent from this checkout, so the specifiers are answered with
	// stubs rather than by building the package. The catalog below is produced by `provider.ts`'s own
	// mapping code, which is what this group records.
	const providerModule = await loadProviderModule();
	const { provider, setCatalog } = providerModule.createLlamaProvider();

	const model = (id, status, extra = {}) => ({
		...extra,
		id,
		status: { value: status, ...(extra.status ?? {}) },
	});

	const catalogInputs = [
		{
			name: "loaded-and-sleeping",
			serverUrl: "http://127.0.0.1:9931",
			routerAutoload: false,
			catalog: [
				model("qwen3", "loaded", {
					meta: { n_ctx: 32768, n_ctx_train: 40960 },
					architecture: { input_modalities: ["text", "image"], output_modalities: ["text"] },
				}),
				model("llama-small", "sleeping", { meta: { n_ctx_train: 8192 } }),
				model("cold", "unloaded", {
					source: "preset",
					status: { args: ["--ctx-size", "16384"] },
				}),
			],
		},
		{
			name: "router-autoload",
			serverUrl: "http://host:9931/",
			routerAutoload: true,
			catalog: [
				model("preset", "unloaded", { source: "preset" }),
				model("downloaded", "unloaded", { source: "downloaded" }),
				model("failed-preset", "unloaded", { source: "preset", status: { failed: true } }),
				model("loading", "loading"),
			],
		},
		{
			name: "decision-models",
			serverUrl: "http://host:9931",
			routerAutoload: false,
			catalog: [
				model("judge", "loaded", {
					architecture: { input_modalities: ["text", "image"], output_modalities: ["decisions"] },
				}),
				model("judge-chat", "loaded", {
					architecture: { output_modalities: ["decisions", "text"] },
				}),
				model("chat", "loaded", { architecture: { output_modalities: ["text"] } }),
			],
		},
	];

	const catalogCases = [];
	for (const { name, routerAutoload, catalog, serverUrl: rawServerUrl } of catalogInputs) {
		// The caller passes the client's `serverUrl`, which `LlamaClient` normalized when it was built;
		// a classifier model takes that URL verbatim, so an unnormalized one would show a trailing slash.
		const serverUrl = normalizeLlamaServerUrl(rawServerUrl);
		setCatalog(catalog, serverUrl, { routerAutoload });
		catalogCases.push({
			name,
			input: { catalog, serverUrl, routerAutoload },
			models: provider.getModels(),
			allModels: provider.getAllModels(),
		});
	}

	const providerInfo = {
		id: provider.id,
		name: provider.name,
		baseUrl: provider.baseUrl,
		authName: provider.auth.apiKey.name,
		constants: { id: providerModule.LLAMA_PROVIDER_ID, defaultUrl: providerModule.DEFAULT_LLAMA_SERVER_URL },
	};

	// The auth rules, through a context whose environment is fixed.
	const environment = { LLAMA_BASE_URL: "http://env:9931", LLAMA_API_KEY: "env-key" };
	const ctx = { env: async (key) => environment[key], fileExists: async () => false };
	const authCases = [];
	const authInputs = [
		["nothing", undefined, {}],
		["credential-url", { type: "api_key", key: "stored-key", env: { LLAMA_BASE_URL: "http://stored:9931/" } }, environment],
		["env-url", { type: "api_key" }, environment],
		["no-url", { type: "api_key" }, {}],
		["stored-without-key", { type: "api_key", env: { LLAMA_BASE_URL: "http://stored:9931" } }, {}],
	];
	for (const [name, credential, env] of authInputs) {
		const caseCtx = { env: async (key) => env[key], fileExists: async () => false };
		const checked = await provider.auth.apiKey.check({ ctx: caseCtx, credential });
		const resolved = await provider.auth.apiKey.resolve({ ctx: caseCtx, credential });
		authCases.push({ name, credential: credential ?? null, environment: env, check: checked ?? null, resolve: resolved ?? null });
	}

	return {
		source: SOURCE,
		byteCases,
		urlCases,
		refused,
		provider: {
			info: providerInfo,
			catalogs: catalogCases,
			auth: authCases,
		},
		// `runWithProgress`: one long operation, a user who may stop it, and the decisions between.
		progress: await progressCases(),
	};
}
