// Golden values for the two system-one transports (`api/cloudflare-workers-ai-system-one.ts` and
// `api/typesafe-system-one.ts`).
//
// Both wrap the shared `classifySystemOne`, so what differs - and what is recorded here - is exactly
// the part each transport owns:
//
//   1. **The request.** The URL the transport builds (a `run` sub-path on Workers AI, `systemone` on
//      TypeSafe), and the body: Workers AI wraps the wire request as `{model, input}`, TypeSafe spreads
//      it after the model id.
//   2. **The image form**, which is the one decision that changes the body's shape: Clef's `images`
//      data-URL list, TypeSafe's `assets` map with the names prepended to the state, or OpenRouter's
//      `state-image-urls` parts. The opt-in header TypeSafe needs is recorded with the same scenario.
//   3. **The output envelope.** Workers AI has two shapes (a direct result and a run record) plus
//      Cloudflare's `errors` array; TypeSafe returns the output itself.
//   4. **The refusals**, each measured: an unsupported api, a text-only model asked for images, a media
//      type the form cannot carry, too many images, and a missing key.
//
// The answers themselves are the shared driver's `noul` mapping, which the existing `system_one.json`
// fixture already covers; the usage split is `parseClassifierUsage`, covered by the cases below because
// it is priced from the classifier's own catalog entry.
//
// Usage: node tools/gen-golden.mjs ai_system_one_transports crates/dpi-ai/tests/fixtures/system_one_transports.json
// (the suite is not registered in `tools/gen-golden.mjs`; run it with the command in the report)

const SOURCE = "/home/malachi/pi/packages/ai/src";
const FIXED_NOW = 1731000000000;

const ANSWER_SET = {
  sentiment: { type: "choice", choice: "good", probabilities: { good: 0.75, bad: 0.25 }, confidence: 0.75 },
  quality: { type: "score", score: 7, confidence: 0.5 },
  spam: { type: "noul", noul: 0.125 },
};

const CONTEXT = {
  state: { text: "hi" },
  questions: {
    sentiment: { type: "choice", instructions: "pick", criteria: { good: "n", bad: "m" } },
    quality: { type: "score", instructions: "grade", criteria: ["low", "high"] },
    spam: { type: "bool", instructions: "is spam", criteria: { true: "t", false: "f" } },
  },
};

function workersModel(overrides = {}) {
  return {
    type: "classifier",
    id: "typesafe/jev",
    name: "Jev",
    api: "cloudflare-workers-ai-system-one",
    provider: "cloudflare-workers-ai",
    baseUrl: "https://api.cloudflare.com/client/v4/accounts/acc/ai",
    input: ["text", "image"],
    cost: { input: 0.1, output: 0.2, cacheRead: 0.01, cacheWrite: 0.02 },
    contextWindow: 128000,
    ...overrides,
  };
}

function typesafeModel(overrides = {}) {
  return {
    type: "classifier",
    id: "jev",
    name: "Jev",
    api: "typesafe-system-one",
    provider: "typesafe",
    baseUrl: "https://api.typesafe.test/v1",
    input: ["text", "image"],
    cost: { input: 10, output: 20, cacheRead: 1, cacheWrite: 2 },
    contextWindow: 128000,
    ...overrides,
  };
}

const PNG = { type: "image", mimeType: "image/png", data: "QUJD" };
const WEBP = { type: "image", mimeType: "image/webp", data: "REVG" };

export async function generate() {
  const workers = await import(`${SOURCE}/api/cloudflare-workers-ai-system-one.ts`);
  const typesafe = await import(`${SOURCE}/api/typesafe-system-one.ts`);

  const realNow = Date.now;
  Date.now = () => FIXED_NOW;
  try {
    const run = async ({ transport, fn, model, context, reply, status = 200, options = { apiKey: "k" } }) => {
      const calls = [];
      const fetch = async (url, init) => {
        const entries =
          init.headers instanceof Headers ? [...init.headers.entries()] : Object.entries(init.headers ?? {});
        calls.push({
          url: String(url),
          method: init.method,
          headers: Object.fromEntries(entries),
          bodyText: typeof init.body === "string" ? init.body : null,
        });
        return new Response(typeof reply === "string" ? reply : JSON.stringify(reply), {
          status,
          headers: { "content-type": "application/json" },
        });
      };
      const result = await fn(model, context ?? CONTEXT, { ...options, fetch });
      return {
        transport,
        model,
        context: context ?? CONTEXT,
        options,
        responseStatus: status,
        replyText: typeof reply === "string" ? reply : JSON.stringify(reply),
        request: calls[0] ?? null,
        requestCount: calls.length,
        result: JSON.parse(JSON.stringify(result)),
      };
    };

    const scenarios = {};

    // Workers AI, direct result: the output is `result` itself.
    scenarios.workers_direct_result = await run({
      transport: "workers", fn: workers.classify,
      model: workersModel({ id: "@cf/cloudflare/clef" }),
      reply: { success: true, result: { model: "clef", answers: ANSWER_SET, usage: { input_tokens: 100, output_tokens: 10 } } },
    });

    // Workers AI, run record: `state` must be `Completed` before `result` is the output.
    scenarios.workers_run_record = await run({
      transport: "workers", fn: workers.classify,
      model: workersModel(),
      reply: {
        success: true,
        result: {
          state: "Completed",
          result: {
            answers: ANSWER_SET,
            usage: {
              input_tokens: 100,
              output_tokens: 10,
              input_tokens_details: { cached_tokens: 40, cache_write_tokens: 10 },
            },
          },
        },
      },
    });

    scenarios.workers_failed = await run({
      transport: "workers", fn: workers.classify,
      model: workersModel(),
      reply: { success: false, errors: [{ message: "first" }, { code: 7 }, { message: "second" }] },
    });

    scenarios.workers_failed_without_messages = await run({
      transport: "workers", fn: workers.classify,
      model: workersModel(),
      reply: { success: false, errors: [{}] },
    });

    scenarios.workers_incomplete = await run({
      transport: "workers", fn: workers.classify,
      model: workersModel(),
      reply: { success: true, result: { state: "Queued" } },
    });

    scenarios.workers_unexpected = await run({
      transport: "workers", fn: workers.classify,
      model: workersModel(),
      reply: { success: true, result: "nope" },
    });

    // Clef takes images as a data-URL list; the state is left alone.
    scenarios.workers_clef_images = await run({
      transport: "workers", fn: workers.classify,
      model: workersModel({ id: "@cf/cloudflare/clef" }),
      context: { ...CONTEXT, images: [PNG, WEBP] },
      reply: { success: true, result: { answers: ANSWER_SET } },
    });

    // TypeSafe models take assets, and need the opt-in header.
    scenarios.typesafe_assets = await run({
      transport: "typesafe", fn: typesafe.classify,
      model: typesafeModel(),
      context: { ...CONTEXT, images: [PNG] },
      reply: { answers: ANSWER_SET, usage: { input_tokens: 50, output_tokens: 5 }, id: "resp-1" },
    });

    // OpenRouter serves the same protocol and takes images in the state instead.
    scenarios.typesafe_openrouter_state_urls = await run({
      transport: "typesafe", fn: typesafe.classify,
      model: typesafeModel({ provider: "openrouter", baseUrl: "https://openrouter.ai/api/v1" }),
      context: { ...CONTEXT, images: [PNG] },
      reply: { answers: ANSWER_SET, usage: { input_tokens: 50, output_tokens: 5, cost: 0.25, is_byok: false } },
    });

    // `compat.imageInput` wins over both defaults, and `compat.sendImageOptInHeader` too.
    scenarios.typesafe_compat_overrides = await run({
      transport: "typesafe", fn: typesafe.classify,
      model: typesafeModel({ compat: { imageInput: "images", sendImageOptInHeader: false } }),
      context: { ...CONTEXT, images: [PNG] },
      reply: { answers: ANSWER_SET },
    });

    // A media type the assets form cannot carry.
    scenarios.typesafe_webp_refused = await run({
      transport: "typesafe", fn: typesafe.classify,
      model: typesafeModel(),
      context: { ...CONTEXT, images: [WEBP] },
      reply: { answers: ANSWER_SET },
    });

    // Clef accepts at most four images.
    scenarios.workers_too_many_images = await run({
      transport: "workers", fn: workers.classify,
      model: workersModel({ id: "@cf/cloudflare/clef" }),
      context: { ...CONTEXT, images: [PNG, PNG, PNG, PNG, PNG] },
      reply: { success: true, result: { answers: ANSWER_SET } },
    });

    // A model that does not accept image input at all.
    scenarios.typesafe_images_unsupported = await run({
      transport: "typesafe", fn: typesafe.classify,
      model: typesafeModel({ input: ["text"] }),
      context: { ...CONTEXT, images: [PNG] },
      reply: { answers: ANSWER_SET },
    });

    // A model on the other transport's api.
    scenarios.typesafe_wrong_api = await run({
      transport: "typesafe", fn: typesafe.classify,
      model: typesafeModel({ api: "cloudflare-workers-ai-system-one" }),
      reply: { answers: ANSWER_SET },
    });

    // No key: nothing is sent.
    scenarios.typesafe_no_api_key = await run({
      transport: "typesafe", fn: typesafe.classify,
      model: typesafeModel(),
      reply: { answers: ANSWER_SET },
      options: {},
    });

    // A rejected status, with Cloudflare's JSON error envelope and with a plain body.
    scenarios.typesafe_error_status = await run({
      transport: "typesafe", fn: typesafe.classify,
      model: typesafeModel(),
      reply: { error: { message: "bad request" } },
      status: 400,
    });
    scenarios.typesafe_error_status_text = await run({
      transport: "typesafe", fn: typesafe.classify,
      model: typesafeModel(),
      reply: "gateway down",
      status: 502,
    });

    // Malformed answers: the request was billed, so usage is reported with the error.
    scenarios.typesafe_missing_answer = await run({
      transport: "typesafe", fn: typesafe.classify,
      model: typesafeModel(),
      reply: { answers: { sentiment: ANSWER_SET.sentiment }, usage: { input_tokens: 10, output_tokens: 2 } },
    });

    return {
      fixedNow: FIXED_NOW,
      scenarios,
    };
  } finally {
    Date.now = realNow;
  }
}
