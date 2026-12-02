// Golden values for Radius's gateway configuration (`providers/radius-config.ts`).
//
// The module turns what a Radius credential carries (and what the gateway serves at `/v1/config`) into
// models, so the cases are the ones a wrong port gets wrong:
//
//   1. **`normalizeRadiusGatewayUrl`** over a URL with and without a scheme, with trailing slashes,
//      with an upper-case scheme, and with neither.
//   2. **`getRadiusCredentialConfig`** over a real credential object: a valid config, one with an entry
//      missing a declared member (dropped, the rest kept), `classifiers` present and absent, and a
//      `gatewayConfig` that is not a config at all.
//   3. **The built lists**: `getRadiusModelsFromConfig`, `getRadiusAllModelsFromConfig` and
//      `getRadiusModels`, which spread the entry and add `api`, `provider` and the config's `baseUrl`.
//   4. **`loadRadiusGatewayConfig`**: a good answer, a non-2xx whose body is reported (trimmed, cut at
//      512 characters), and a body that is not a config.
//
// Usage: node tools/gen-golden.mjs ai_radius_config crates/dpi-ai/tests/fixtures/radius_config.json
// (not registered in `tools/gen-golden.mjs`; see the report for the direct command)

const SOURCE = "/home/malachi/pi/packages/ai/src";

const MODEL = {
  id: "radius/chat",
  name: "Radius Chat",
  reasoning: true,
  thinkingLevelMap: { off: null, minimal: "low", low: "low", medium: "medium", high: "high" },
  input: ["text", "image"],
  cost: { input: 1, output: 2, cacheRead: 0.5, cacheWrite: 0.75 },
  contextWindow: 128000,
  maxTokens: 8192,
};

const CLASSIFIER = {
  id: "radius/classify",
  name: "Radius Classify",
  input: ["text"],
  cost: { input: 0.1, output: 0, cacheRead: 0, cacheWrite: 0 },
  contextWindow: 32000,
};

function credential(config) {
  return {
    type: "oauth",
    refresh: "r",
    access: "a",
    expires: 1731000000000,
    ...(config === undefined ? {} : { gatewayConfig: config }),
  };
}

export async function generate() {
  const radius = await import(`${SOURCE}/providers/radius-config.ts`);

  const urls = [
    "radius.pi.dev",
    "radius.pi.dev///",
    "http://radius.pi.dev/",
    "HTTP://RADIUS.PI.DEV/",
    "https://radius.pi.dev",
    "https://radius.pi.dev/v1/",
    "https://",
    "",
    "ftp://radius.pi.dev",
  ].map((value) => ({ value, normalized: radius.normalizeRadiusGatewayUrl(value) }));

  const configCases = [
    {
      name: "valid",
      config: { baseUrl: "https://radius.test", models: [MODEL], classifiers: [CLASSIFIER] },
    },
    {
      name: "invalid-entry-dropped",
      config: {
        baseUrl: "https://radius.test",
        models: [MODEL, { id: "bad", name: "Bad", input: ["text"], cost: MODEL.cost, contextWindow: 1 }],
        classifiers: [CLASSIFIER, { id: "bad" }, "nope"],
      },
    },
    {
      name: "no-classifiers-member",
      config: { baseUrl: "https://radius.test", models: [MODEL] },
    },
    {
      name: "classifiers-not-an-array",
      config: { baseUrl: "https://radius.test", models: [MODEL], classifiers: "nope" },
    },
    { name: "no-base-url", config: { models: [MODEL] } },
    { name: "no-models", config: { baseUrl: "https://radius.test" } },
    { name: "models-not-an-array", config: { baseUrl: "https://radius.test", models: {} } },
    { name: "not-an-object", config: "nope" },
    { name: "array", config: [MODEL] },
    { name: "missing-config", config: undefined },
  ];
  const credentials = configCases.map((testCase) => {
    const stored = credential(testCase.config);
    const config = radius.getRadiusCredentialConfig(stored);
    return {
      name: testCase.name,
      credential: stored,
      config: config ?? null,
      models: config
        ? radius.getRadiusModelsFromConfig("radius", config).map((model) => model)
        : null,
      allModels: config
        ? radius.getRadiusAllModelsFromConfig("radius", config).map((model) => model)
        : null,
      fromCredential: radius.getRadiusModels("radius", stored).length,
    };
  });

  const realFetch = globalThis.fetch;
  const load = async ({ reply, status = 200, apiKey = "k", gateway = "https://radius.test" }) => {
    const calls = [];
    globalThis.fetch = async (url, init) => {
      calls.push({
        url: String(url),
        method: init.method ?? "GET",
        headers: Object.fromEntries(
          init.headers instanceof Headers ? [...init.headers.entries()] : Object.entries(init.headers ?? {}),
        ),
      });
      return new Response(typeof reply === "string" ? reply : JSON.stringify(reply), {
        status,
        headers: { "content-type": "application/json" },
      });
    };
    try {
      const config = await radius.loadRadiusGatewayConfig(gateway, apiKey);
      return {
        request: calls[0] ?? null,
        gateway,
        responseStatus: status,
        replyText: typeof reply === "string" ? reply : JSON.stringify(reply),
        config,
        error: null,
      };
    } catch (error) {
      return {
        request: calls[0] ?? null,
        gateway,
        responseStatus: status,
        replyText: typeof reply === "string" ? reply : JSON.stringify(reply),
        config: null,
        error: error instanceof Error ? error.message : String(error),
      };
    } finally {
      globalThis.fetch = realFetch;
    }
  };

  const loads = {
    ok: await load({ reply: { baseUrl: "https://radius.test", models: [MODEL] } }),
    no_key: await load({ reply: { baseUrl: "https://radius.test", models: [] }, apiKey: undefined }),
    error_status: await load({ reply: { error: { message: "nope" } }, status: 500 }),
    long_error_body: await load({ reply: "x".repeat(600), status: 502 }),
    whitespace_error_body: await load({ reply: "  spaced out  \n", status: 503 }),
    not_a_config: await load({ reply: { baseUrl: 1 } }),
    garbage_body: await load({ reply: "not json" }),
    trailing_slash_gateway: await load({
      reply: { baseUrl: "https://radius.test", models: [] },
      gateway: "https://radius.test/",
    }),
  };

  return { urls, credentials, loads };
}
