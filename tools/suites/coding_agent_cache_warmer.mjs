// Golden values for the prompt cache warmer (`core/cache-warmer.ts`).
//
// The module is a state machine over time: it arms a timer, decides at the timer, sends a refresh,
// re-arms, and stops for one of eight reasons. Recording it means driving the real class with a clock
// and a timer the suite controls, which is what `vi.useFakeTimers()` does in the original's own test.
// This suite installs the same two fakes itself, so the recording runs under plain `node`:
//
//   * `Date.now` returns a counter the steps move.
//   * `setTimeout`/`clearTimeout` go through a queue of `{ dueAt, callback }`, so a step can fire a
//     timer at its own due time (`advance`), fire it late (`jump` then `fire`), or fire it now with
//     the clock already past the deadline.
//
// Each scenario is a list of steps and, after every step, the observed state: the status object, every
// refresh request made so far with the options it carried, every decision event an extension saw,
// every usage entry appended, and every timer delay armed. That is the whole observable contract.
//
// The scenarios cover the eight stop reasons (disabled, unreplayable, no lifetime, caching off, no
// economics, below threshold, stopped by extension, context changed, agent settled, both safety
// limits, deadline missed), the two profitable paths (streaming and idle), an extension override in
// each direction, a refused refresh, an error result, and the replacement of a run whose refresh is
// still in flight.
//
// Two groups are recorded apart from the scenarios because they are pure functions of a value:
// `formatCacheWarmingStatus` over a corpus of status objects, and `formatCacheWarmingUsage` over
// costs and notes.
//
// Usage: node tools/gen-golden.mjs coding_agent_cache_warmer \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_cache_warmer.json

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

/** The real timers, captured before any scenario replaces them. */
const REAL_SET_TIMEOUT = globalThis.setTimeout;
const REAL_CLEAR_TIMEOUT = globalThis.clearTimeout;
const REAL_DATE_NOW = Date.now;

/** Runs one turn of the macrotask queue, so a detached refresh promise can settle. */
async function flush() {
	await new Promise((resolve) => REAL_SET_TIMEOUT(resolve, 0));
	await new Promise((resolve) => REAL_SET_TIMEOUT(resolve, 0));
}

/** The fake clock and timer queue. Installed for the length of one scenario. */
function installFakes(startMs = 0) {
	let now = startMs;
	let nextId = 1;
	let timers = [];
	const armed = [];

	Date.now = () => now;
	globalThis.setTimeout = (callback, delay) => {
		const id = nextId++;
		const dueAt = now + Math.max(0, Number(delay) || 0);
		timers.push({ id, dueAt, callback });
		armed.push({ delayMs: String(delay), dueAt: String(dueAt) });
		// `run.timer.unref?.()` - the original unrefs its timer; a queue has nothing to unref.
		return { id, unref() {} };
	};
	globalThis.clearTimeout = (handle) => {
		if (!handle) return;
		timers = timers.filter((timer) => timer.id !== handle.id);
	};

	return {
		now: () => now,
		setNow(value) {
			now = value;
		},
		advanceTo(value) {
			now = value;
		},
		/** Fires every timer due at or before `now`, each at its own due time. */
		async fireDue() {
			for (;;) {
				const due = timers
					.filter((timer) => timer.dueAt <= now)
					.sort((a, b) => a.dueAt - b.dueAt)[0];
				if (!due) return;
				timers = timers.filter((timer) => timer.id !== due.id);
				now = Math.max(now, due.dueAt);
				due.callback();
				await flush();
			}
		},
		/** Fires every timer now, ignoring its due time (a timer that ran late). */
		async fireLate() {
			const due = timers.slice();
			timers = [];
			for (const timer of due) {
				timer.callback();
				await flush();
			}
		},
		armed,
		restore() {
			Date.now = REAL_DATE_NOW;
			globalThis.setTimeout = REAL_SET_TIMEOUT;
			globalThis.clearTimeout = REAL_CLEAR_TIMEOUT;
		},
	};
}

/**
 * Serialises a status with every number as its exact decimal text.
 *
 * The decision's figures are a whole ULP from round decimals (`0.051750000000000004`), and a JSON
 * reader without `float_roundtrip` would parse a different double; `String(number)` is JavaScript's
 * shortest text that parses back to the same value.
 */
function serializeStatus(status) {
	return {
		state: status.state ?? null,
		reason: status.reason ?? null,
		nextWarmAt: status.nextWarmAt === undefined ? null : String(status.nextWarmAt),
		decision: status.decision
			? {
					phase: status.decision.phase,
					warmCost: String(status.decision.warmCost),
					missCost: String(status.decision.missCost),
					continuationProbability: String(status.decision.continuationProbability),
					expectedSavings: String(status.decision.expectedSavings),
					economicsAvailable: status.decision.economicsAvailable,
					action: status.decision.action,
				}
			: null,
		extensionOverride: status.extensionOverride ?? null,
	};
}

/** A model, only the members the policy reads varying. */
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
		contextWindow: 200_000,
		maxTokens: 8192,
		...overrides,
	};
}

const MODELS = {
	// A model whose thinking is adaptive, so a reasoning request is replayable.
	adaptive: model({ id: "claude-opus-4-6", compat: { forceAdaptiveThinking: true }, promptCache: { short: 300, long: 3600 } }),
	// A model whose thinking is budget-based, so a reasoning request is not replayable.
	budget: model({ id: "claude-sonnet-4-5", compat: {}, promptCache: { short: 300, long: 3600 } }),
	// No cache lifetime at all. Adaptive, so the request itself is replayable and the missing
	// lifetime is the only reason warming stops.
	unknown: model({ promptCache: undefined, compat: { forceAdaptiveThinking: true } }),
	// A two-hour lifetime, which puts the first refresh past the one-hour limit.
	twoHour: model({ promptCache: { short: 300, long: 7200 }, compat: { forceAdaptiveThinking: true } }),
	// A five-minute lifetime: the refresh lands at 4m30s.
	fiveMinute: model({ promptCache: { short: 300 }, compat: { forceAdaptiveThinking: true } }),
};

/** The branch whose last assistant message carries `promptTokens`. */
function branch(promptTokens) {
	return [
		{
			type: "message",
			id: "a",
			parentId: null,
			timestamp: new Date(0).toISOString(),
			message: {
				role: "assistant",
				content: [],
				api: "anthropic-messages",
				provider: "anthropic",
				model: "claude-opus-4-6",
				stopReason: "length",
				timestamp: 0,
				usage: {
					input: 0,
					output: 10,
					cacheRead: promptTokens,
					cacheWrite: 0,
					totalTokens: promptTokens + 10,
					cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
				},
			},
		},
	];
}

/** The warm request's options, with the members the refresh has to preserve. */
function requestOptions(overrides = {}) {
	return { reasoning: "high", sessionId: "s", ...overrides };
}

/**
 * Runs one scenario against a real `CacheWarmer` and answers what was observed after every step.
 *
 * `config` fixes the mode, the branch and the extension's answer; `steps` are the actions.
 */
async function runScenario(warming, config, steps) {
	const fakes = installFakes(config.startMs ?? 0);
	const calls = [];
	const events = [];
	const usage = [];
	const warmed = [];
	const state = {
		mode: config.mode,
		current: true,
		release: null,
		result: config.result ?? "length",
	};

	const session = {
		appendUsage(kind, provider, modelId, entryUsage, note) {
			usage.push({
				kind,
				provider,
				model: modelId,
				cost: String(entryUsage.cost.total),
				note: note ?? null,
			});
			return { type: "usage", kind, provider, model: modelId, usage: entryUsage, note };
		},
		getBranch: () => branch(config.promptTokens),
	};

	const models = {
		streamSimple(sourceModel, _context, options) {
			calls.push({
				model: sourceModel.id,
				maxTokens: String(options?.maxTokens),
				maxRetries: String(options?.maxRetries),
				disableContinuation: options?.disableContinuation ?? null,
				reasoning: options?.reasoning ?? null,
				sessionId: options?.sessionId ?? null,
				signal: options?.signal,
			});
			const answer = () =>
				config.result === "error"
					? { ...assistantMessage(sourceModel), stopReason: "error" }
					: { ...assistantMessage(sourceModel), stopReason: "length" };
			const promise =
				config.result === "pending"
					? new Promise((resolve) => {
							state.release = () => resolve(answer());
						})
					: Promise.resolve(answer());
			return { result: () => promise };
		},
	};

	const warmer = new warming.CacheWarmer(models, session, () => state.mode, async (event) => {
		events.push({
			type: "cache_warming_decision",
			warmCost: String(event.warmCost),
			missCost: String(event.missCost),
			continuationProbability: String(event.continuationProbability),
			action: event.action,
		});
		switch (config.decide ?? "pass") {
			case "pass":
				return event.action;
			case "warm":
				return "warm";
			case "stop":
				return "stop";
			case "throw":
				throw new Error("extension failed");
			case "late-warm":
				await Promise.resolve();
				fakes.setNow(config.lateNow);
				return "warm";
			default:
				throw new Error(`unknown decide ${config.decide}`);
		}
	});
	warmer.onWarmed = (entry) => warmed.push(entry.note ?? null);

	const record = () => {
		const calls_ = calls.map((call) => ({
			model: call.model,
			maxTokens: call.maxTokens,
			maxRetries: call.maxRetries,
			disableContinuation: call.disableContinuation,
			reasoning: call.reasoning,
			sessionId: call.sessionId,
			aborted: call.signal ? call.signal.aborted : null,
		}));
		const status = serializeStatus(warmer.status);
		return {
			status,
			rendered: warming.formatCacheWarmingStatus(warmer.status, fakes.now()),
			calls: calls_,
			events: events.map((event) => ({ ...event })),
			usage: usage.map((entry) => ({ ...entry })),
			warmed: [...warmed],
			armed: fakes.armed.map((timer) => ({ delayMs: timer.delayMs, dueAt: timer.dueAt })),
		};
	};

	const observations = [];
	try {
		for (const step of steps) {
			switch (step.op) {
				case "start": {
					const sourceModel = MODELS[step.model ?? config.model ?? "adaptive"];
					warmer.start(
						{
							model: sourceModel,
							context: { messages: [] },
							options: requestOptions({ ...config.options, ...step.options }),
						},
						() => state.current,
					);
					break;
				}
				case "advance":
					fakes.advanceTo(fakes.now() + step.ms);
					await fakes.fireDue();
					break;
				case "jump":
					fakes.setNow(fakes.now() + step.ms);
					break;
				case "fire":
					await fakes.fireLate();
					break;
				case "settle":
					warmer.onAgentSettled();
					break;
				case "mode":
					state.mode = step.value;
					break;
				case "modeChange":
					warmer.onModeChanged();
					break;
				case "current":
					state.current = step.value;
					break;
				case "cancel":
					warmer.cancel();
					break;
				case "release":
					state.release?.();
					await flush();
					break;
				default:
					throw new Error(`unknown step ${step.op}`);
			}
			observations.push({ step: step.op, ...record() });
		}
	} finally {
		fakes.restore();
	}
	return {
		name: config.name,
		// The configuration the steps ran under, recorded so the port's test replays the same
		// scenario without a second copy of these values.
		config: {
			mode: config.mode,
			promptTokens: config.promptTokens,
			model: config.model ?? "adaptive",
			// The options the request carried: the defaults plus the scenario's overrides, which is
			// what `requestOptions` builds at the `start` step.
			options: requestOptions(config.options ?? {}),
			decide: config.decide ?? "pass",
			result: config.result ?? "length",
			startMs: config.startMs ?? 0,
			lateNow: config.lateNow ?? 0,
		},
		steps: steps.map((step) => step),
		observations,
	};
}

/** The message a refresh answers with. */
function assistantMessage(sourceModel) {
	return {
		role: "assistant",
		content: [],
		api: sourceModel.api,
		provider: sourceModel.provider,
		model: sourceModel.id,
		stopReason: "length",
		timestamp: 0,
		usage: {
			input: 0,
			output: 1,
			cacheRead: 100,
			cacheWrite: 0,
			totalTokens: 101,
			cost: { input: 0, output: 0, cacheRead: 0.01, cacheWrite: 0, total: 0.01 },
		},
	};
}

/** `formatCacheWarmingStatus`'s corpus: one entry per state, economics verdict and override. */
function statusCorpus(warming) {
	const decisions = {
		warmIdle: {
			phase: "idle",
			warmCost: 0.013,
			missCost: 0.621,
			continuationProbability: 0.6,
			expectedSavings: 0.36,
			economicsAvailable: true,
			action: "warm",
		},
		stopIdle: {
			phase: "idle",
			warmCost: 0.09,
			missCost: 0.31,
			continuationProbability: 0.15,
			expectedSavings: -0.0435,
			economicsAvailable: true,
			action: "stop",
		},
		warmStreaming: {
			phase: "streaming",
			warmCost: 0.05,
			missCost: 0.5,
			continuationProbability: 1,
			expectedSavings: 0.45,
			economicsAvailable: true,
			action: "warm",
		},
		unavailable: {
			phase: "idle",
			warmCost: 0,
			missCost: 0,
			continuationProbability: 0.15,
			expectedSavings: 0,
			economicsAvailable: false,
			action: "stop",
		},
	};
	const cases = [];
	for (const [name, decision] of Object.entries(decisions)) {
		for (const state of ["inactive", "scheduled", "refreshing"]) {
			for (const extensionOverride of [undefined, false, true]) {
				for (const nextWarmAt of [undefined, 0, 222_000, 3_600_000]) {
					const status = { state, decision };
					if (state === "inactive") status.reason = "expected savings below threshold";
					if (nextWarmAt !== undefined) status.nextWarmAt = nextWarmAt;
					if (extensionOverride !== undefined) status.extensionOverride = extensionOverride;
					cases.push({
						name: `${name}/${state}/${extensionOverride ?? "absent"}/${nextWarmAt ?? "absent"}`,
						status,
						now: 0,
						rendered: warming.formatCacheWarmingStatus(status, 0),
					});
				}
			}
		}
	}
	// The statuses a stop can leave behind, which carry no decision or an override.
	for (const status of [
		{ state: "inactive", reason: "waiting for first request" },
		{ state: "inactive", reason: "cache warming disabled" },
		{ state: "inactive", reason: "cache economics unavailable" },
		{ state: "inactive" },
		{
			state: "inactive",
			reason: "stopped by extension",
			extensionOverride: true,
			decision: decisions.stopIdle,
		},
		{
			state: "inactive",
			reason: "cache economics unavailable",
			decision: decisions.unavailable,
		},
	]) {
		cases.push({
			name: `stop/${status.reason ?? "no reason"}`,
			status,
			now: 0,
			rendered: warming.formatCacheWarmingStatus(status, 0),
		});
	}
	return cases;
}

/** `formatCacheWarmingUsage`'s corpus: costs whose tail decides the trimming. */
function usageCorpus(warming) {
	const costs = [0, 0.02949725, 0.03, 0.1, 0.123456, 0.1234565, 1, 1.5, -0.5, 12.3456789, 0.000001];
	const notes = [undefined, "extension override", ""];
	const cases = [];
	for (const cost of costs) {
		for (const note of notes) {
			cases.push({
				cost: String(cost),
				note: note ?? null,
				rendered: warming.formatCacheWarmingUsage(cost, note),
			});
		}
	}
	return cases;
}

export async function generate() {
	const warming = await import(`${REPOSITORY_ROOT}/packages/coding-agent/src/core/cache-warmer.ts`);

	const scenarios = [];
	const run = (config, steps) => runScenario(warming, config, steps);
	const base = { mode: "idle", promptTokens: 100_000 };

	scenarios.push(
		await run(
			{ ...base, name: "warm-then-repeat" },
			[
				{ op: "start" },
				{ op: "advance", ms: 269_999 },
				{ op: "advance", ms: 1 },
				{ op: "advance", ms: 270_000 },
				{ op: "cancel" },
			],
		),
	);
	scenarios.push(
		await run({ ...base, name: "deadline-missed", startMs: 0 }, [
			{ op: "start" },
			// A timer delayed by sleep: the clock is past the deadline before it runs.
			{ op: "jump", ms: 285_001 },
			{ op: "fire" },
		]),
	);
	scenarios.push(
		await run({ ...base, name: "deadline-missed-after-extension", decide: "late-warm", lateNow: 285_001 }, [
			{ op: "start" },
			{ op: "jump", ms: 270_000 },
			{ op: "fire" },
		]),
	);
	scenarios.push(
		await run({ ...base, name: "unprofitable", promptTokens: 3_000 }, [
			{ op: "start" },
			{ op: "advance", ms: 270_000 },
		]),
	);
	scenarios.push(
		await run({ ...base, name: "forced-by-extension", promptTokens: 3_000, decide: "warm" }, [
			{ op: "start" },
			{ op: "advance", ms: 270_000 },
			{ op: "cancel" },
		]),
	);
	scenarios.push(
		await run({ ...base, name: "vetoed-by-extension", decide: "stop" }, [
			{ op: "start" },
			{ op: "advance", ms: 270_000 },
		]),
	);
	scenarios.push(
		await run({ ...base, name: "extension-failure-falls-back", decide: "throw" }, [
			{ op: "start" },
			{ op: "advance", ms: 270_000 },
			{ op: "cancel" },
		]),
	);
	scenarios.push(
		await run({ ...base, name: "economics-unavailable", promptTokens: 0 }, [
			{ op: "start" },
			{ op: "advance", ms: 270_000 },
		]),
	);
	scenarios.push(
		await run({ ...base, name: "disabled-at-start", mode: "off" }, [{ op: "start" }]),
	);
	scenarios.push(
		await run({ ...base, name: "disabled-while-armed" }, [
			{ op: "start" },
			{ op: "mode", value: "off" },
			{ op: "modeChange" },
			{ op: "advance", ms: 270_000 },
		]),
	);
	scenarios.push(
		await run({ ...base, name: "unreplayable-request", model: "budget", options: { reasoning: "high" } }, [
			{ op: "start" },
		]),
	);
	scenarios.push(
		await run({ ...base, name: "no-cache-lifetime", model: "unknown" }, [{ op: "start" }]),
	);
	scenarios.push(
		await run({ ...base, name: "caching-disabled-by-request", options: { cacheRetention: "none" } }, [
			{ op: "start" },
		]),
	);
	scenarios.push(
		await run({ ...base, name: "context-changed" }, [
			{ op: "start" },
			{ op: "current", value: false },
			{ op: "advance", ms: 270_000 },
		]),
	);
	scenarios.push(
		await run({ ...base, name: "streaming-mode-settled", mode: "streaming" }, [
			{ op: "start" },
			{ op: "settle" },
		]),
	);
	scenarios.push(
		await run({ ...base, name: "idle-settled-warms-idle", mode: "idle" }, [
			{ op: "start" },
			{ op: "settle" },
			{ op: "advance", ms: 270_000 },
			{ op: "cancel" },
		]),
	);
	scenarios.push(
		await run({ ...base, name: "idle-safety-limit", options: { cacheRetention: "long" } }, [
			{ op: "start" },
			{ op: "settle" },
		]),
	);
	scenarios.push(
		await run({ ...base, name: "one-hour-limit", model: "twoHour", options: { cacheRetention: "long" } }, [
			{ op: "start" },
		]),
	);
	scenarios.push(
		await run({ ...base, name: "replaced-while-refreshing", result: "pending" }, [
			{ op: "start" },
			{ op: "advance", ms: 270_000 },
			{ op: "start" },
			{ op: "release" },
			{ op: "cancel" },
		]),
	);
	scenarios.push(
		await run({ ...base, name: "error-refresh-not-recorded", result: "error" }, [
			{ op: "start" },
			{ op: "advance", ms: 270_000 },
		]),
	);
	scenarios.push(
		await run({ ...base, name: "scheduled-status", promptTokens: 100_000 }, [
			{ op: "start" },
			{ op: "advance", ms: 135_000 },
		]),
	);

	return {
		// The model objects the scenarios used, so the port's test builds the same ones.
		models: MODELS,
		scenarios,
		statuses: statusCorpus(warming),
		usage: usageCorpus(warming),
	};
}
