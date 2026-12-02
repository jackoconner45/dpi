// Golden values for the prompt cache warming policy (`packages/ai/src/cache-warming.ts`).
//
// Every expectation here was recorded by importing the real TypeScript module and calling it. The
// point of the corpus is the decision function: `evaluateCacheWarming` is a comparison of money
// against a fixed threshold, so a port that mis-rounds, mis-tiers or swaps a probability produces a
// different verdict on some input and the same verdict almost everywhere else. The cases therefore
// sit on both sides of every boundary rather than at convenient round numbers:
//
//   1. **`getCacheWarmingDelayMs`** over lifetimes at and around the 10-second floor and the
//      ten-second-margin crossover, including fractional milliseconds.
//   2. **`getPromptCacheTtlMs`** over the retention tiers, the `PI_CACHE_RETENTION` opt-in, a model
//      with no lifetime for the tier, and caching off.
//   3. **`isCacheWarmingReplayable`** over reasoning and non-reasoning requests, Anthropic and
//      non-Anthropic APIs, and `forceAdaptiveThinking` true, false and absent.
//   4. **`getCacheWarmingRequestOptions`** spread over a fully populated option object, so every
//      member the spread preserves is recorded rather than assumed.
//   5. **`evaluateCacheWarming`** over a grid: prompt sizes that put expected savings just under,
//      at, and over the threshold in both phases, priced with a cache-write rate, without one, and
//      with a tier that only applies above its own token count.
//
// Usage: node tools/gen-golden.mjs ai_cache_warming \
//   crates/dpi-ai/tests/fixtures/cache_warming.json

import { writeFileSync } from "node:fs";
import { registerHooks } from "node:module";

const REPOSITORY_ROOT = "/home/malachi/pi";
const AI_SOURCE = `${REPOSITORY_ROOT}/packages/ai/src`;

// The module imports `./models.ts` and `./utils/provider-env.ts` by relative path, which resolves
// without any mapping: only the `@earendil-works/pi-*` specifiers need one, and this module has
// none. The hook is still registered so a future import cannot silently resolve to a missing
// `dist/` entry.
registerHooks({
	resolve(specifier, context, nextResolve) {
		if (specifier.startsWith("@earendil-works/pi-ai")) {
			const sub = specifier.slice("@earendil-works/pi-ai".length).replace(/^\//, "");
			const target = sub ? `${AI_SOURCE}/${sub}.ts` : `${AI_SOURCE}/index.ts`;
			return { url: `file://${target}`, shortCircuit: true };
		}
		return nextResolve(specifier, context);
	},
});

const warming = await import(`${AI_SOURCE}/cache-warming.ts`);

/** A model, as the original's `Model<Api>` needs it. Only the members the policy reads vary. */
function model(overrides = {}) {
	return {
		id: "m",
		name: "M",
		api: "anthropic-messages",
		provider: "anthropic",
		baseUrl: "https://example.test",
		input: ["text"],
		cost: { input: 15, output: 75, cacheRead: 1.5, cacheWrite: 18.75 },
		reasoning: true,
		contextWindow: 200000,
		maxTokens: 8192,
		...overrides,
	};
}

/** `Cost` variants the decision prices differently. */
const COSTS = {
	// Both a read and a write rate: a miss is billed as a cache write.
	write: { input: 15, output: 75, cacheRead: 1.5, cacheWrite: 18.75 },
	// No write rate: a miss is billed as plain input.
	noWrite: { input: 15, output: 75, cacheRead: 1.5, cacheWrite: 0 },
	// Neither: no economics are available at all.
	free: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
	// A write rate cheaper than the read rate, which clamps `missCost` at zero.
	inverted: { input: 1, output: 75, cacheRead: 18.75, cacheWrite: 1 },
	// A single tier that applies above 100k input tokens, at different rates.
	tiered: {
		input: 15,
		output: 75,
		cacheRead: 1.5,
		cacheWrite: 18.75,
		tiers: [{ inputTokensAbove: 100_000, input: 30, output: 150, cacheRead: 3, cacheWrite: 37.5 }],
	},
};

export async function generate() {
	const delays = [];
	for (const ttlMs of [
		0, 1, 999, 9_999, 10_000, 10_001, 10_999, 11_000, 11_111, 11_112, 20_000, 60_000, 90_001,
		100_000, 299_999, 300_000, 300_001, 3_600_000, 86_400_000,
	]) {
		delays.push({ ttlMs, delayMs: warming.getCacheWarmingDelayMs(ttlMs) ?? null });
	}

	const ttlCases = [
		{ name: "short-default", model: model({ promptCache: { short: 300, long: 3600 } }), options: {} },
		{ name: "long-explicit", model: model({ promptCache: { short: 300, long: 3600 } }), options: { cacheRetention: "long" } },
		{ name: "short-explicit", model: model({ promptCache: { short: 300, long: 3600 } }), options: { cacheRetention: "short" } },
		{ name: "none", model: model({ promptCache: { short: 300, long: 3600 } }), options: { cacheRetention: "none" } },
		{ name: "env-long", model: model({ promptCache: { short: 300, long: 3600 } }), options: { env: { PI_CACHE_RETENTION: "long" } } },
		{ name: "env-short", model: model({ promptCache: { short: 300, long: 3600 } }), options: { env: { PI_CACHE_RETENTION: "short" } } },
		{ name: "env-empty", model: model({ promptCache: { short: 300, long: 3600 } }), options: { env: { PI_CACHE_RETENTION: "" } } },
		{ name: "explicit-beats-env", model: model({ promptCache: { short: 300, long: 3600 } }), options: { cacheRetention: "none", env: { PI_CACHE_RETENTION: "long" } } },
		{ name: "no-long-tier", model: model({ promptCache: { short: 300 } }), options: { cacheRetention: "long" } },
		{ name: "no-short-tier", model: model({ promptCache: { long: 3600 } }), options: {} },
		{ name: "no-prompt-cache", model: model({ promptCache: undefined }), options: {} },
		{ name: "empty-prompt-cache", model: model({ promptCache: {} }), options: {} },
		{ name: "fractional", model: model({ promptCache: { short: 0.5, long: 2.25 } }), options: { cacheRetention: "long" } },
	];
	const ttl = ttlCases.map((testCase) => ({
		name: testCase.name,
		model: testCase.model,
		options: testCase.options,
		ttlMs: warming.getPromptCacheTtlMs(testCase.model, testCase.options) ?? null,
	}));

	const replayCases = [
		{ name: "budget-reasoning", model: model({ id: "claude-sonnet-4-5", compat: {} }), options: { reasoning: "medium" } },
		{ name: "budget-no-reasoning", model: model({ id: "claude-sonnet-4-5", compat: {} }), options: {} },
		{ name: "budget-undefined-options", model: model({ id: "claude-sonnet-4-5", compat: {} }), options: undefined },
		{ name: "adaptive-reasoning", model: model({ id: "claude-opus-4-6", compat: { forceAdaptiveThinking: true } }), options: { reasoning: "medium" } },
		{ name: "adaptive-flag-false", model: model({ compat: { forceAdaptiveThinking: false } }), options: { reasoning: "high" } },
		{ name: "adaptive-flag-absent", model: model({ compat: {} }), options: { reasoning: "low" } },
		{ name: "no-compat", model: model({ compat: undefined }), options: { reasoning: "medium" } },
		{ name: "openai", model: model({ api: "openai-completions", provider: "openai", cost: COSTS.noWrite }), options: { reasoning: "medium" } },
		{ name: "openai-no-reasoning", model: model({ api: "openai-completions", provider: "openai" }), options: {} },
		{ name: "other-reasoning", model: model({ api: "mistral-conversations" }), options: { reasoning: "max" } },
	];
	const replay = replayCases.map((testCase) => ({
		name: testCase.name,
		model: testCase.model,
		options: testCase.options,
		replayable: warming.isCacheWarmingReplayable(testCase.model, testCase.options),
	}));

	// `getCacheWarmingRequestOptions` with every member set, so the spread's preservation of each is
	// recorded. `signal` is not JSON, so the suite substitutes a marker object and records whether the
	// returned object still holds the caller's signal or the one it was given.
	const signal = { name: "caller-signal" };
	const refreshSignal = { name: "refresh-signal" };
	const requestOptions = {
		apiKey: "sk-test",
		env: { PI_CACHE_RETENTION: "long" },
		headers: { "x-a": "1" },
		timeoutMs: 30_000,
		maxRetries: 3,
		maxRetryDelayMs: 5_000,
		temperature: 0.5,
		topP: 0.9,
		maxTokens: 4096,
		transport: "sse",
		cacheRetention: "long",
		sessionId: "s",
		disableContinuation: false,
		metadata: { k: "v" },
		reasoning: "high",
		thinkingBudgets: { high: 8000 },
		signal,
	};
	const refreshed = warming.getCacheWarmingRequestOptions(requestOptions, refreshSignal);
	const requestOptionsCase = {
		options: requestOptions,
		// `signal` is an `AbortSignal` and cannot be written as JSON; only its identity matters.
		copiedCallerSignal: refreshed.signal === signal,
		replacedSignal: refreshed.signal === refreshSignal,
		// The spread is a shallow copy, so the input must be unmodified.
		inputUnchanged: {
			maxTokens: requestOptions.maxTokens,
			disableContinuation: requestOptions.disableContinuation,
			maxRetries: requestOptions.maxRetries,
			signalIsCaller: requestOptions.signal === signal,
		},
		refreshed: Object.fromEntries(
			Object.entries(refreshed).filter(
				([key]) =>
					key !== "signal" &&
					// An option object's functions have no JSON form; this fixture holds none.
					typeof refreshed[key] !== "function",
			),
		),
	};

	// The decision grid. Prompt sizes are chosen from the arithmetic backwards: with the write-rate
	// cost, `missCost` is `promptTokens * (cacheWrite - cacheRead) / 1e6` and `warmCost` is
	// `promptTokens * cacheRead / 1e6 + output / 1e6`, so the streaming break-even is around
	// 100k / (18.75 - 1.5 - 1.5) tokens and the idle one is fifteen times further out.
	//
	// Every monetary figure is recorded as `String(number)` - JavaScript's shortest text that parses
	// back to the same double - because the interesting values are a whole ULP away from a round
	// decimal (`0.051750000000000004`) and a JSON reader without `float_roundtrip` would quietly
	// parse a different double. The test parses that text with a correctly-rounded parser, so the
	// comparison is exact rather than approximate.
	const decisions = [];
	const promptSizes = [
		0, 1, 10, 100, 1_000, 3_000, 3_400, 3_500, 3_600, 5_000, 10_000, 50_000, 100_000, 100_001,
		200_000, 500_000, 1_000_000,
	];
	for (const [costName, cost] of Object.entries(COSTS)) {
		for (const promptTokens of promptSizes) {
			for (const phase of ["streaming", "idle"]) {
				const priced = model({ cost });
				const decision = warming.evaluateCacheWarming(priced, promptTokens, phase);
				decisions.push({
					cost: costName,
					model: priced,
					promptTokens,
					phase,
					decision: {
						phase: decision.phase,
						warmCost: String(decision.warmCost),
						missCost: String(decision.missCost),
						continuationProbability: String(decision.continuationProbability),
						expectedSavings: String(decision.expectedSavings),
						economicsAvailable: decision.economicsAvailable,
						action: decision.action,
					},
				});
			}
		}
	}
	// The same all-zero pricing once more, at a large prompt: a repeat rather than a sixth shape,
	// recorded so the grid's size and verdict split are stable in the test.
	{
		const priced = model({ cost: COSTS.free });
		const decision = warming.evaluateCacheWarming(priced, 500_000, "streaming");
		decisions.push({
			cost: "free",
			model: priced,
			promptTokens: 500_000,
			phase: "streaming",
			decision: {
				phase: decision.phase,
				warmCost: String(decision.warmCost),
				missCost: String(decision.missCost),
				continuationProbability: String(decision.continuationProbability),
				expectedSavings: String(decision.expectedSavings),
				economicsAvailable: decision.economicsAvailable,
				action: decision.action,
			},
		});
	}

	return {
		constants: {
			maxAgeMs: warming.CACHE_WARMING_MAX_AGE_MS,
			maxIdleAgeMs: warming.CACHE_WARMING_MAX_IDLE_AGE_MS,
			minimumExpectedSavings: warming.CACHE_WARMING_MINIMUM_EXPECTED_SAVINGS,
			idleContinuationProbability: warming.CACHE_WARMING_IDLE_CONTINUATION_PROBABILITY,
		},
		delays,
		ttl,
		replay,
		requestOptions: requestOptionsCase,
		decisions,
	};
}
