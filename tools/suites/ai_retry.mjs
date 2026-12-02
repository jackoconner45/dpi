// Golden values for `utils/retry.ts`'s agent-level retry and `utils/uuid.ts`'s id generator.
//
// Both are stateful in ways a reading of the code does not make obvious, so the fixture records the
// full trace rather than a final value:
//
//   * `retryDelayMs` is recorded as the delay *text* each policy/attempt pair produces, because the
//     original's safe-integer guard turns a fractional or overflowing delay into
//     `Number.MAX_SAFE_INTEGER` and then the cap, which is not the value the arithmetic suggests.
//   * `retryAssistantCall` runs for real against a scripted `produce` and records, in order, every
//     callback it fired with its arguments, the delays it asked for, the number of attempts made,
//     and the message it returned. The three behaviours that matter are all in that trace: an
//     aborted message ends the loop without a retry, `onRetryFinished` fires only once a retry was
//     scheduled, and an abort during the backoff sleep comes back as a synthesised aborted message
//     with `errorMessage` removed.
//   * the sleep is the original's real `setTimeout`, so an abort "during the sleep" is produced by
//     aborting the controller from a 1ms timer while the sleep waits five seconds. No case waits for
//     its full delay.
//   * `uuidv7` keeps module state (a monotonic floor and a 41-bit sequence), so every case imports a
//     fresh module instance through a cache-busting query string. `crypto.getRandomValues` and
//     `Date.now` are scripted per call, so the ids are exact and the floor and sequence rules are
//     visible in the hex.
//
// Delays and callback arguments are recorded as *text*, not as numbers: the original formats them
// with `String(number)`, which is the same rule the port applies when it writes a JSON number, so
// comparing text also pins `Number.MAX_SAFE_INTEGER` and the caps exactly.
//
// Usage: node tools/gen-golden.mjs ai_retry crates/dpi-ai/tests/fixtures/ai_retry.json

const UUID_SOURCE = "file:///home/malachi/pi/packages/ai/src/utils/uuid.ts";

const { isRetryableAssistantError, retryAssistantCall, retryDelayMs } = await import(
	"/home/malachi/pi/packages/ai/src/utils/retry.ts"
);

/** `String(number)`, which is what the original's template literals produce. */
const numberText = (value) => String(value);

// ---------------------------------------------------------------------------------------------
// retryDelayMs: the exponential backoff, made safe and capped.
// ---------------------------------------------------------------------------------------------

function delayCases() {
	const policies = [
		["plain_500", { baseDelayMs: 500 }],
		["plain_1", { baseDelayMs: 1 }],
		["plain_40k", { baseDelayMs: 40_000 }],
		["zero_base", { baseDelayMs: 0 }],
		["fractional_base", { baseDelayMs: 1.5 }],
		["fractional_base_half", { baseDelayMs: 0.5 }],
		["negative_base", { baseDelayMs: -500 }],
		["cap_1200", { baseDelayMs: 500, maxAgentDelayMs: 1200 }],
		["cap_zero", { baseDelayMs: 500, maxAgentDelayMs: 0 }],
		["cap_negative", { baseDelayMs: 500, maxAgentDelayMs: -1 }],
		["cap_under_base", { baseDelayMs: 7000, maxAgentDelayMs: 100 }],
		["cap_above_default", { baseDelayMs: 1000, maxAgentDelayMs: 1_000_000 }],
		["cap_max_safe", { baseDelayMs: 1, maxAgentDelayMs: Number.MAX_SAFE_INTEGER }],
		["cap_max_value", { baseDelayMs: 1, maxAgentDelayMs: Number.MAX_VALUE }],
	];
	const attempts = [0, 1, 2, 3, 5, 10, 40, 52, 53, 54, 1024, 2000];
	const cases = [];
	for (const [policyName, policy] of policies) {
		for (const attempt of attempts) {
			cases.push({
				name: `${policyName}_attempt_${attempt}`,
				input: {
					baseDelayMs: policy.baseDelayMs,
					maxAgentDelayMs: policy.maxAgentDelayMs ?? null,
					attempt,
				},
				expected: numberText(retryDelayMs(policy, attempt)),
			});
		}
	}
	// A NaN base delay is not a safe integer either, so the cap is what comes out.
	cases.push({
		name: "nan_base",
		input: { baseDelayMs: Number.NaN, maxAgentDelayMs: null, attempt: 1 },
		expected: numberText(retryDelayMs({ baseDelayMs: Number.NaN }, 1)),
	});
	return cases;
}

// ---------------------------------------------------------------------------------------------
// isRetryableAssistantError: the classifier the loop consults.
// ---------------------------------------------------------------------------------------------

/**
 * The corpus. Every entry is a text some provider actually produces, a near-miss that a phrase list
 * would get wrong (a status code inside a longer number, a bare "provider unavailable", a quota
 * phrase that also says "rate limit"), or a case that exercises one construct of the pattern.
 */
function classifierCases() {
	const texts = [
		// Transient load and status codes.
		"overloaded",
		"overloaded_error: Overloaded",
		"server_busy",
		"servers are currently busy",
		"currently experiencing high demand",
		"model is at capacity",
		"admission ceiling 60s",
		"rate limit exceeded",
		"rate-limit exceeded",
		"ratelimit exceeded",
		"rate limit: 5",
		"too many requests",
		"rate increased too quickly",
		"429 Too Many Requests",
		"503 Service Unavailable",
		"status code 500",
		"error 502",
		"error 503",
		"error 504",
		"http 520",
		"http 524",
		"http 525",
		// A code inside a longer number or word is not a code.
		"error 5030",
		"request id 4291",
		"x503",
		"503_x",
		"sent 15030 bytes",
		"request id ab5030cd",
		// Availability wording: "temporarily" is required.
		"the service is temporarily unavailable",
		"service unavailable",
		"provider is temporarily unavailable",
		"provider unavailable",
		"provider is unavailable",
		"internal server error",
		"internal_error",
		"server_error",
		"server error",
		"provider returned error",
		"Provider returned an error",
		"the upstream provider returned an error",
		// Anthropic's mid-stream internal error.
		"{\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"Unable to complete\"}}",
		"\"type\": \"api_error\"",
		"exceeded request buffer limit while retrying upstream",
		"unable to forward upstream",
		"upstream request failed",
		"upstream_request_failed",
		"upstream_stream_read_error",
		"the stream was interrupted",
		"http/2 stream failed",
		"http2 stream failed",
		// Transport failures.
		"network_error",
		"network error",
		"connection_error",
		"connection error",
		"connection refused",
		"connection lost",
		"connection closed",
		"other side closed",
		"fetch failed",
		"request to https://x failed, reason: ",
		"request to https://x failed, reason: socket hang up",
		"getaddrinfo ENOTFOUND api.example.com",
		"read ECONNRESET",
		"read ECONNRESETX",
		"xECONNRESET",
		"write EPIPE",
		"connect ETIMEDOUT 1.2.3.4:443",
		"ECONNABORTED",
		"ECONNREFUSED",
		"connection reset by peer",
		"ENOTFOUND",
		"EAI_AGAIN",
		"upstream connect error",
		"reset before headers",
		"socket hang up",
		"socket connection was closed",
		"timed out",
		"time out",
		"timeout",
		"terminated",
		// WebSocket transports.
		"websocket closed",
		"websocket_error",
		"websocket connection limit reached",
		"websocket_connection_limit_reached",
		// Premature stream endings.
		"stream ended without finish",
		"stream ended before message_stop",
		"stream ended before a terminal response event",
		"http2 request did not get a response",
		"provider finish_reason: error",
		"provider stopped with: error",
		"returned an empty response",
		"stopped before completing the response",
		"stream disconnected before completion",
		"cut short after the reply had begun",
		"the provider ended the response before it was complete",
		"connection to the provider was reset",
		"reported a failure while generating the response",
		"pending stream has been canceled",
		"retry delay of 120s",
		"you can retry your request",
		"try your request again",
		"please retry your request",
		"repeat the request later",
		"ResourceExhausted",
		"subscription_sharing_usage_unavailable",
		"subscription_sharing_user_unavailable",
		// Terminal account, quota and billing limits. Each vetoes a transient phrase where it appears.
		"GoUsageLimitError",
		"FreeUsageLimitError",
		"Monthly usage limit reached",
		"please add available balance",
		"insufficient_quota",
		"insufficient_quota: You exceeded your current quota",
		"out of budget",
		"quota exceeded",
		"billing",
		"subscription_sharing_usage_limit_exceeded",
		"subscription_sharing_workplace_individual_usage_limit_exceeded",
		"{\"code\":1308}",
		"{\"code\":\"1308\"}",
		"{\"code\": 1308}",
		"{\"code\":13080}",
		"{\"code\":11308}",
		"code: 1308",
		"429 insufficient_quota",
		"model is at capacity, insufficient_quota",
		"503 error: quota exceeded",
		"rate limit reached: Monthly usage limit reached",
		// A code with no leading digit and no trailing one: `520 tokens` and a bare `524` both count,
		// which is why the guard is a digit test and not a word boundary.
		"HTTP 429",
		"status 500",
		"520 tokens",
		"524",
		"525 cloudflare",
		// Overlapping constructs: a transient phrase in a terminal one, and vice versa.
		"throttling error: rate limit",
		"service unavailable: overloaded",
		"rate limit: overloaded",
		// Not retryable at all.
		"internal error",
		"\"type\":\"api_error\"",
		"getaddrinfo ENOTFOUND",
		"websocket error",
		"available balance",
		"anything at all",
		"Invalid request: the model does not support images",
		"",
	];
	return texts.map((text) => ({
		name: text.length === 0 ? "<empty>" : text,
		input: { text },
		expected: String(isRetryableAssistantError(assistantMessage("error", text))),
	}));
}

// ---------------------------------------------------------------------------------------------
// retryAssistantCall: the scripted loop and its callback trace.
// ---------------------------------------------------------------------------------------------

/** A faux assistant message, in the shape the port's `AssistantMessage` deserialises. */
function assistantMessage(stopReason, errorMessage) {
	return {
		role: "assistant",
		content: [{ type: "text", text: `attempt:${stopReason}` }],
		api: "faux",
		provider: "faux",
		model: "faux",
		usage: {
			input: 1,
			output: 1,
			cacheRead: 0,
			cacheWrite: 0,
			totalTokens: 2,
			cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
		},
		stopReason,
		...(errorMessage === undefined ? {} : { errorMessage }),
		timestamp: 1731000000000,
	};
}

/** A script entry -> the message that attempt produced. */
function messageFor(entry) {
	if (entry.startsWith("error:")) {
		return assistantMessage("error", entry.slice("error:".length));
	}
	if (entry === "error-empty") return assistantMessage("error", "");
	if (entry === "error-no-message") return assistantMessage("error");
	if (entry === "aborted") return assistantMessage("aborted", "the caller cancelled");
	if (entry === "aborted-no-error") return assistantMessage("aborted");
	return assistantMessage(entry);
}

/**
 * Runs one scenario: a scripted `produce`, a policy, an abort trigger, and a recording callback set.
 *
 * `abort` is `null`, `"before"` (the signal is already aborted before the loop starts), `"sleep"` (a
 * 1ms timer aborts while the backoff sleep waits), or a retry number (that retry's
 * `onRetryScheduled` aborts, before its sleep begins). `throws` makes the second produce call reject.
 */
async function loopCase(spec) {
	const controller = new AbortController();
	const trace = [];
	const delays = [];
	let attempts = 0;
	let aborted = false;

	const abortNow = () => {
		if (!aborted) {
			aborted = true;
			controller.abort();
		}
	};
	if (spec.abort === "before") abortNow();

	const produce = async () => {
		const index = Math.min(attempts, spec.script.length - 1);
		attempts += 1;
		if (spec.throws && attempts === 2) throw new Error("produce failed");
		return messageFor(spec.script[index]);
	};

	const callbacks = {
		onRetryScheduled(attempt, maxAttempts, delayMs, errorMessage) {
			trace.push(
				`scheduled ${attempt}/${numberText(maxAttempts)} delay=${numberText(delayMs)} error=${errorMessage}`,
			);
			delays.push(numberText(delayMs));
			if (spec.abort === attempt) abortNow();
			if (spec.abort === "sleep") setTimeout(abortNow, 1);
		},
		onRetryAttemptStart() {
			trace.push("attempt-start");
		},
		onRetryFinished(success, attempt, finalError) {
			trace.push(
				`finished success=${success} attempt=${attempt} error=${finalError === undefined ? "<none>" : finalError}`,
			);
		},
	};

	let result;
	let threw;
	try {
		result = await retryAssistantCall(produce, spec.policy, controller.signal, callbacks);
	} catch (error) {
		threw = String(error?.message ?? error);
	}

	return {
		name: spec.name,
		input: {
			policy: spec.policy ?? null,
			script: spec.script.map((entry) => JSON.stringify(messageFor(entry))),
			abort: spec.abort === undefined ? null : spec.abort,
			throws: spec.throws === true,
		},
		expected: {
			trace: JSON.stringify(trace),
			delays: JSON.stringify(delays),
			attempts,
			result: result === undefined ? null : JSON.stringify(result),
			threw: threw ?? null,
		},
	};
}

async function loopCases() {
	const enabled = (maxRetries, baseDelayMs, maxAgentDelayMs) => ({
		enabled: true,
		maxRetries,
		baseDelayMs,
		maxAgentDelayMs,
	});

	const specs = [
		// No policy at all: one attempt, nothing fired.
		{ name: "no_policy_success", policy: undefined, script: ["stop"], abort: null },
		{ name: "no_policy_error", policy: undefined, script: ["error:503 Service Unavailable"], abort: null },
		// A disabled policy behaves the same as an absent one.
		{ name: "disabled_policy", policy: { enabled: false, maxRetries: 3, baseDelayMs: 1 }, script: ["error:503 Service Unavailable"], abort: null },
		{ name: "zero_retries", policy: enabled(0, 1), script: ["error:503 Service Unavailable"], abort: null },
		// Success after retries: finished(true) with the last retry number.
		{ name: "success_after_one_retry", policy: enabled(3, 1), script: ["error:503 Service Unavailable", "stop"], abort: null },
		{ name: "success_after_two_retries", policy: enabled(3, 1), script: ["error:503 Service Unavailable", "error:connection reset by peer", "stop"], abort: null },
		// Every non-error, non-abort stop is a success.
		{ name: "length_is_success", policy: enabled(2, 1), script: ["error:503 Service Unavailable", "length"], abort: null },
		{ name: "tool_use_is_success", policy: enabled(2, 1), script: ["error:503 Service Unavailable", "toolUse"], abort: null },
		// Exhausted budget: the last error message is returned and reported.
		{ name: "exhausted", policy: enabled(2, 1), script: ["error:503 Service Unavailable", "error:connection reset by peer", "error:overloaded"], abort: null },
		// A non-retryable failure ends the loop at once, and reports the final error.
		{ name: "non_retryable_first", policy: enabled(3, 1), script: ["error:insufficient_quota"], abort: null },
		{ name: "non_retryable_after_retry", policy: enabled(3, 1), script: ["error:503 Service Unavailable", "error:insufficient_quota"], abort: null },
		// An error with no message, or an empty one, is not retryable: the classifier needs the text.
		{ name: "error_without_message", policy: enabled(3, 1), script: ["error-no-message"], abort: null },
		{ name: "error_with_empty_message", policy: enabled(3, 1), script: ["error-empty"], abort: null },
		// Aborted messages are terminal, and reported unsuccessfully once a retry happened.
		{ name: "aborted_first", policy: enabled(3, 1), script: ["aborted"], abort: null },
		{ name: "aborted_no_error_first", policy: enabled(3, 1), script: ["aborted-no-error"], abort: null },
		{ name: "aborted_after_retry", policy: enabled(3, 1), script: ["error:503 Service Unavailable", "aborted"], abort: null },
		{ name: "aborted_after_retry_no_error", policy: enabled(3, 1), script: ["error:503 Service Unavailable", "aborted-no-error"], abort: null },
		// Abort during the backoff sleep: the previous failure comes back as an aborted message with
		// the error text dropped, and the finished callback reports that error text.
		{ name: "abort_during_sleep", policy: enabled(3, 1, 5000), script: ["error:503 Service Unavailable"], abort: "sleep" },
		{ name: "abort_during_sleep_after_retry", policy: enabled(3, 1, 5000), script: ["error:503 Service Unavailable", "error:connection reset by peer"], abort: "sleep" },
		// A signal already aborted before the loop starts: the sleep rejects at once.
		{ name: "abort_before_start", policy: enabled(3, 1, 5000), script: ["error:503 Service Unavailable"], abort: "before" },
		// Abort from the first retry's scheduled callback, before its sleep begins.
		{ name: "abort_from_scheduled", policy: enabled(3, 1, 5000), script: ["error:503 Service Unavailable"], abort: 1 },
		// The budget is a JavaScript number: fractional and negative values decide `attempt >=`.
		{ name: "fractional_budget", policy: enabled(1.5, 1), script: ["error:503 Service Unavailable", "error:connection reset by peer", "error:overloaded"], abort: null },
		{ name: "negative_budget", policy: enabled(-1, 1), script: ["error:503 Service Unavailable"], abort: null },
		// A capped delay: the trace shows the cap, not 2^attempt.
		{ name: "capped_delay", policy: enabled(5, 100, 250), script: ["error:503 Service Unavailable", "error:503 Service Unavailable", "error:503 Service Unavailable", "stop"], abort: null },
		// A rejecting call propagates, after the callbacks that already fired.
		{ name: "produce_throws", policy: enabled(3, 1), script: ["error:503 Service Unavailable"], abort: null, throws: true },
	];

	const cases = [];
	for (const spec of specs) cases.push(await loopCase(spec));
	return cases;
}

// ---------------------------------------------------------------------------------------------
// uuidv7: the monotonic floor, the 41-bit sequence and the two RangeErrors.
// ---------------------------------------------------------------------------------------------

/**
 * Runs a list of steps against a fresh module instance.
 *
 * Each step is `{ at, now, random }`: `at` is the explicit timestamp (`null` for the no-argument
 * call), `now` is what `Date.now` returns for that call, and `random` is the 16 bytes
 * `crypto.getRandomValues` fills. Both stubs read the current step, because one call may use either
 * or both: the no-argument call reads the clock, a rejected timestamp reads neither the clock nor
 * the CSPRNG.
 */
async function uuidCase({ name, steps }) {
	let current = steps[0];
	const realCrypto = Object.getOwnPropertyDescriptor(globalThis, "crypto");
	const realNow = Date.now;
	Object.defineProperty(globalThis, "crypto", {
		configurable: true,
		writable: true,
		value: {
			getRandomValues(bytes) {
				bytes.set(current.random);
				return bytes;
			},
		},
	});
	Date.now = () => current.now;

	try {
		const { uuidv7 } = await import(`${UUID_SOURCE}?case=${encodeURIComponent(name)}`);
		const results = [];
		for (const step of steps) {
			current = step;
			try {
				// `step.at` is the original value, so a `NaN` argument stays a `NaN` argument.
				results.push({ id: step.at === null ? uuidv7() : uuidv7(step.at) });
			} catch (error) {
				results.push({ error: `${error.constructor.name}: ${error.message}` });
			}
		}
		return {
			name,
			input: {
				// `at` is recorded as text, not as a number: a JSON number has no `NaN`, `Infinity`
				// or "the argument was absent", and all three are cases here.
				steps: steps.map((step) => ({
					at: step.at === null ? null : String(step.at),
					now: step.now,
					random: step.random,
				})),
			},
			expected: JSON.stringify(results),
		};
	} finally {
		Date.now = realNow;
		if (realCrypto === undefined) delete globalThis.crypto;
		else Object.defineProperty(globalThis, "crypto", realCrypto);
	}
}

/** Sixteen bytes from a seed, so every step draws something distinct. */
function bytes(seed) {
	return Array.from({ length: 16 }, (_, index) => (seed * 31 + index * 7) % 256);
}

async function uuidCases() {
	return [
		// The plain sequence: the first call seeds the sequence from bytes 1..=5, each later call
		// increments it, and the timestamp is the same. The ids differ only in the sequence bits.
		await uuidCase({
			name: "same_millisecond_sequence",
			steps: [
				{ at: 1731000000000, now: 0, random: bytes(1) },
				{ at: 1731000000000, now: 0, random: bytes(2) },
				{ at: 1731000000000, now: 0, random: bytes(3) },
			],
		}),
		// The no-argument call reads the clock, and the floor holds when it steps backwards.
		await uuidCase({
			name: "monotonic_floor",
			steps: [
				{ at: null, now: 1731000000000, random: bytes(1) },
				{ at: null, now: 1731000005000, random: bytes(2) },
				{ at: null, now: 1731000000100, random: bytes(3) },
				{ at: null, now: 1731000000100, random: bytes(4) },
			],
		}),
		// A supplied timestamp is preserved and does not move the floor, so a follower id can sort
		// before its predecessor. That is the original's behaviour, not an oversight.
		await uuidCase({
			name: "supplied_timestamp_ignores_floor",
			steps: [
				{ at: null, now: 1731000000000, random: bytes(1) },
				{ at: 1731000000000, now: 1731000009000, random: bytes(2) },
				{ at: 1000, now: 1731000009000, random: bytes(3) },
				{ at: null, now: 1731000009000, random: bytes(4) },
			],
		}),
		// The extremes of the timestamp range, and the values around it. A rejected timestamp reads
		// neither the clock nor the CSPRNG, which the next step's id confirms.
		await uuidCase({
			name: "timestamp_range",
			steps: [
				{ at: 0, now: 0, random: bytes(1) },
				{ at: 281474976710655, now: 0, random: bytes(2) },
				{ at: 281474976710656, now: 0, random: bytes(3) },
				{ at: -1, now: 0, random: bytes(4) },
				{ at: 1.5, now: 0, random: bytes(5) },
				{ at: Number.NaN, now: 0, random: bytes(6) },
				{ at: Number.POSITIVE_INFINITY, now: 0, random: bytes(7) },
				{ at: 281474976710655, now: 0, random: bytes(8) },
			],
		}),
		// The sequence's low bits land in byte 11 with the random low bit kept, and bytes 12..=15
		// stay random: two draws that differ only there give ids that differ only there.
		await uuidCase({
			name: "random_byte_layout",
			steps: [
				{ at: 1000, now: 0, random: Array.from({ length: 16 }, () => 0) },
				{ at: 1000, now: 0, random: Array.from({ length: 16 }, () => 255) },
				{ at: 1000, now: 0, random: Array.from({ length: 16 }, (_, index) => (index % 2 === 0 ? 0 : 255)) },
			],
		}),
		// A clock that is not an integer is refused before the sequence is touched.
		await uuidCase({
			name: "fractional_clock",
			steps: [
				{ at: null, now: 1000.5, random: bytes(1) },
				{ at: null, now: 1000, random: bytes(2) },
			],
		}),
		// A seed with bit 40 set exercises byte 6's sequence nibble; the next step's seed does not.
		await uuidCase({
			name: "sequence_high_bits",
			steps: [
				{ at: 1731000000000, now: 0, random: [0, 0x1f, 0xff, 0xff, 0xff, 0xff, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7] },
				{ at: 1731000000000, now: 0, random: [0, 0, 0, 0, 0, 0, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7] },
			],
		}),
	];
}

export async function generate() {
	return {
		retryDelay: delayCases(),
		retryClassification: classifierCases(),
		retryLoop: await loopCases(),
		uuidv7: await uuidCases(),
	};
}
