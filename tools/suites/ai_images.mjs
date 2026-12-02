// Golden values for the image-generation surface (`images.ts`, `images-api-registry.ts`,
// `api/openrouter-images.ts`).
//
// Three things are recorded, all from the real implementation:
//
//   1. **The registry's decisions.** Importing `images.ts` registers `openrouter-images`; a model on
//      another api is refused by the registration's own check, and a model whose api nothing serves is
//      refused by the dispatch. Both messages are recorded verbatim because a caller reads them.
//   2. **One full request and its result**, through a scripted `fetch`: the URL the `openai` SDK
//      joins, the header list (minus the SDK's own `x-stainless-*`, which describe the SDK rather
//      than the request), the body text whose member order is `buildParams`'s declaration order, and
//      the `AssistantImages` the adapter reports - output blocks, `responseId`, and the usage split.
//   3. **The edge cases the port could get wrong**: `modalities` read off the model's `output`, an
//      `image_config` that is absent when neither hint is set, an `onPayload` replacement, a rejected
//      status, a missing key, and response images that are not `data:` URLs.
//
// `image-models.ts` is not recorded: it reads `models.generated.ts`, whose `providers/data/*.json`
// inputs are gitignored and absent from this checkout, so the module cannot even be imported.
//
// Usage: node tools/gen-golden.mjs ai_images crates/dpi-ai/tests/fixtures/images.json

import { registerHooks } from "node:module";

// `openrouter-images.ts` imports the `openai` SDK and `../utils/*.ts`; nothing here needs a workspace
// subpath, but the hook keeps a future import from resolving to a missing `dist/`.
registerHooks({
	resolve(specifier, context, nextResolve) {
		if (specifier.startsWith("@earendil-works/pi-ai")) {
			const sub = specifier.slice("@earendil-works/pi-ai".length).replace(/^\//, "");
			const target = sub
				? `/home/malachi/pi/packages/ai/src/${sub}.ts`
				: "/home/malachi/pi/packages/ai/src/index.ts";
			return { url: `file://${target}`, shortCircuit: true };
		}
		return nextResolve(specifier, context);
	},
});

const SOURCE = "/home/malachi/pi/packages/ai/src";
const FIXED_NOW = 1731000000000;

/** The catalog entry the adapter reads: `output` decides `modalities`, prices decide the cost. */
function model(overrides = {}) {
	return {
		type: "image",
		id: "google/gemini-2.5-flash-image-preview",
		name: "Gemini 2.5 Flash Image",
		api: "openrouter-images",
		provider: "openrouter",
		baseUrl: "https://openrouter.ai/api/v1",
		input: ["text", "image"],
		cost: { input: 0.3, output: 2.5, cacheRead: 0.03, cacheWrite: 0.375 },
		output: ["image", "text"],
		...overrides,
	};
}

/** A reply whose `choices[0].message` carries text and images. */
const REPLY = {
	id: "gen-1759000000-abc",
	object: "chat.completion",
	model: "google/gemini-2.5-flash-image-preview",
	choices: [
		{
			index: 0,
			finish_reason: "stop",
			message: {
				role: "assistant",
				content: "Here is the image.",
				images: [
					{ type: "image_url", image_url: { url: "data:image/png;base64,iVBORw0KGgo=" } },
					{ image_url: "data:image/webp;base64,UklGRg==" },
					{ image_url: "https://example.test/remote.png" },
					{ image_url: { url: "data:image/jpeg;base64," } },
					{ image_url: { url: "data:;base64,QUJD" } },
					{ image_url: { url: "data:image/gif;base64,QU\nJD" } },
					{ image_url: {} },
					{},
				],
			},
		},
	],
	usage: {
		prompt_tokens: 1000,
		completion_tokens: 200,
		prompt_tokens_details: { cached_tokens: 400, cache_write_tokens: 100 },
	},
};

export async function generate() {
	const { generateImages } = await import(`${SOURCE}/api/openrouter-images.ts`);
	const registry = await import(`${SOURCE}/images-api-registry.ts`);
	const images = await import(`${SOURCE}/images.ts`);

	const realNow = Date.now;
	Date.now = () => FIXED_NOW;
	try {
		// The registry's two refusals, verbatim.
		const refusals = {};
		try {
			await images.generateImages({ ...model(), api: "custom-images" }, { input: [] });
			refusals.noProvider = null;
		} catch (error) {
			refusals.noProvider = error instanceof Error ? error.message : String(error);
		}
		try {
			await registry
				.getImagesApiProvider("openrouter-images")
				.generateImages({ ...model(), api: "other-images" }, { input: [] });
			refusals.mismatchedApi = null;
		} catch (error) {
			refusals.mismatchedApi = error instanceof Error ? error.message : String(error);
		}

		const registered = ["openrouter-images", "custom-images", "nope"].map((api) => ({
			api,
			registered: registry.getImagesApiProvider(api) !== undefined,
		}));

		/** One scenario: a scripted reply, the request it received, and the result that came back. */
		const run = async ({ reply, status = 200, options = {}, onPayload, context, model_ = model() }) => {
			const calls = [];
			const fetch = async (url, init) => {
				const entries =
					init.headers instanceof Headers ? [...init.headers.entries()] : Object.entries(init.headers ?? {});
				calls.push({
					url: String(url),
					method: init.method,
					headers: Object.fromEntries(entries.filter(([name]) => !name.startsWith("x-stainless-"))),
					sdkHeaderNames: entries
						.filter(([name]) => name.startsWith("x-stainless-"))
						.map(([name]) => name)
						.sort(),
					bodyText: typeof init.body === "string" ? init.body : null,
					body: typeof init.body === "string" ? JSON.parse(init.body) : null,
				});
				const text = typeof reply === "string" ? reply : JSON.stringify(reply);
				return new Response(text, {
					status,
					headers: { "content-type": "application/json" },
				});
			};
			const recordedOptions = { ...options };
			const result = await generateImages(model_, context ?? { input: [] }, {
				...options,
				fetch,
				...(onPayload
					? {
							onPayload: (payload) => {
								const next = onPayload(payload);
								return next === undefined ? undefined : next;
							},
						}
					: {}),
			});
			return {
				request: calls[0] ?? null,
				requestCount: calls.length,
				// The inputs, recorded so the port can replay them without recomputing anything.
				model: model_,
				context: context ?? { input: [] },
				options: JSON.parse(JSON.stringify(recordedOptions)),
				responseStatus: status,
				replyText: typeof reply === "string" ? reply : JSON.stringify(reply),
				// The expected output.
				result: JSON.parse(JSON.stringify(result)),
			};
		};

		const scenarios = {};

		scenarios.text_and_images = await run({
			reply: REPLY,
			options: { apiKey: "sk-test", aspectRatio: "16:9", size: "2K" },
			context: {
				input: [
					{ type: "text", text: "A lighthouse at dusk" },
					{
						type: "image",
						mimeType: "image/png",
						data: "iVBORw0KGgo=",
					},
				],
			},
		});

		// `output: ["image"]` only: `modalities` must drop text, and no `image_config` is written.
		scenarios.image_only_model = await run({
			reply: { id: "gen-2", choices: [{ index: 0, message: { role: "assistant", content: null } }] },
			options: { apiKey: "sk-test" },
			model_: model({ output: ["image"] }),
		});

		// Usage shapes: no details at all, and a cache write larger than the reported cached count.
		scenarios.usage_without_details = await run({
			reply: {
				id: "gen-3",
				choices: [],
				usage: { prompt_tokens: 10, completion_tokens: 5 },
			},
			options: { apiKey: "sk-test" },
		});
		scenarios.usage_write_exceeds_cached = await run({
			reply: {
				id: "gen-4",
				choices: [],
				usage: {
					prompt_tokens: 10,
					completion_tokens: 5,
					prompt_tokens_details: { cached_tokens: 2, cache_write_tokens: 6 },
				},
			},
			options: { apiKey: "sk-test" },
		});
		scenarios.no_usage = await run({
			reply: { id: "gen-5", choices: [] },
			options: { apiKey: "sk-test" },
		});

		// `onPayload` may replace the body the adapter built.
		scenarios.payload_replaced = await run({
			reply: { id: "gen-6", choices: [] },
			options: { apiKey: "sk-test", aspectRatio: "1:1" },
			onPayload: (payload) => ({ ...payload, extra: "added", size: "4K" }),
		});

		// A rejected status, and a body that is not JSON.
		scenarios.error_status_json = await run({
			reply: { error: { message: "insufficient credits", code: 402 } },
			status: 402,
			options: { apiKey: "sk-test" },
		});
		scenarios.error_status_text = await run({
			reply: "gateway down",
			status: 502,
			options: { apiKey: "sk-test" },
		});
		scenarios.error_status_empty = await run({
			reply: "",
			status: 500,
			options: { apiKey: "sk-test" },
		});

		// No key: the adapter never sends anything.
		scenarios.no_api_key = await run({ reply: { id: "gen-7", choices: [] } });

		// Header overrides: a caller header wins, and `null` removes one.
		scenarios.header_overrides = await run({
			reply: { id: "gen-8", choices: [] },
			options: { apiKey: "sk-test", headers: { "X-Trace": "abc", accept: null } },
			model_: model({ headers: { "X-Model": "1", "X-Trace": "model" } }),
		});

		// The client refuses an empty key the same way it refuses a missing one.
		scenarios.empty_api_key = await run({
			reply: { id: "gen-9", choices: [] },
			options: { apiKey: "" },
		});

		return {
			fixedNow: FIXED_NOW,
			model: model(),
			registered,
			refusals,
			scenarios,
		};
	} finally {
		Date.now = realNow;
	}
}
