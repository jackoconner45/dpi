// Independent cross-check of the retry classifier: the real TypeScript against the real Rust.
//
// This is not an oracle suite. `tests/fixtures/ai_retry.json` already records 143 classification cases
// and is the oracle; this script exists to answer a narrower question before trusting it.
//
// A previous implementation of `isRetryableAssistantError` was a substring phrase list that matched
// the recorded corpus while disagreeing with the original on 39 of 117 texts a reader would write,
// because the original's patterns are regexes with lookarounds (`503` must not match `error 5030`) and
// optional characters (`rate.?limit`). A recorded corpus can only catch that if it happens to contain
// the discriminating text, so this generates the discriminating text directly.
//
// Usage: node tools/suites/ai_retry_probe.mjs   (prints the TypeScript verdicts as JSON)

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

/**
 * Texts built to separate a phrase list from a regex.
 *
 * Each group names the rule it probes. A phrase list that passes the recorded corpus usually fails one
 * of these, which is exactly what happened once already in this port.
 */
const PROBES = [
	// A bare status code must match; a code with digits after it must not (the original's lookarounds).
	["503", "503"],
	["error 5030", "5030"],
	["error 503", "503 looks like a code"],
	["request id 4291", "4291"],
	["429", "429"],
	["4290", "4290"],
	["500", "500"],
	["5002", "5002"],
	["502 Bad Gateway", "502"],
	["5021", "5021"],
	// Optional characters: `rate.?limit` matches both spellings, `rate limit` does not match `ratelimit`.
	["rate limit", "rate.?limit"],
	["ratelimit", "rate.?limit"],
	["RATE LIMIT", "case fold"],
	["RateLimit exceeded", "rate.?limit"],
	// Word boundaries around a status code.
	["status:503", "503 delimited by punctuation"],
	["status-503-x", "503 delimited by dashes"],
	["a503b", "503 inside a word"],
	// The retryable phrases the original lists.
	["overloaded", "overloaded"],
	["Overloaded", "overloaded, case folded"],
	["overloaded_error", "overloaded_error"],
	["server_busy", "server_busy"],
	["server busy", "server busy"],
	["too many requests", "too many requests"],
	["internal server error", "internal server error"],
	["internal error", "internal error"],
	["bad gateway", "bad gateway"],
	["service unavailable", "service unavailable"],
	["gateway timeout", "gateway timeout"],
	["timeout", "timeout"],
	["ETIMEDOUT", "ETIMEDOUT"],
	["ECONNRESET", "ECONNRESET"],
	["fetch failed", "fetch failed"],
	["socket hang up", "socket hang up"],
	["network error", "network error"],
	["connection reset", "connection reset"],
	["connection refused", "connection refused"],
	// The non-retryable limits, which must win over a retryable phrase in the same text.
	["insufficient_quota", "insufficient_quota"],
	["quota exceeded", "quota exceeded"],
	["billing hard limit", "billing hard limit"],
	["invalid api key", "invalid api key"],
	["credit balance is too low", "credit balance"],
	["your account is not active", "account inactive"],
	// Both kinds present: the limit must win.
	["insufficient_quota: overloaded", "limit beats retryable"],
	["rate limit exceeded on 503", "limit phrase and code"],
	// Texts that resemble a phrase but are not one.
	["overload", "a prefix of `overloaded`"],
	["loadover", "a suffix of `overloaded`"],
	["time out", "a spaced form of `timeout`"],
	["", "the empty string"],
	["ok", "an unrelated word"],
	["the request succeeded", "an unrelated sentence"],
];

/** One `AssistantMessage` with an error stop reason and `errorMessage`, as the classifier reads it. */
function message(errorMessage) {
	return {
		role: "assistant",
		content: [],
		provider: "anthropic",
		model: "claude-opus-4-7",
		stopReason: "error",
		errorMessage,
		timestamp: 1_700_000_000_000,
	};
}

const { isRetryableAssistantError } = await import(
	`${REPOSITORY_ROOT}/packages/ai/src/utils/retry.ts`
);

const results = PROBES.map(([text, why]) => ({
	text,
	why,
	retryable: isRetryableAssistantError(message(text)),
}));

process.stdout.write(JSON.stringify(results, null, "\t"));
process.stderr.write(`ai_retry_probe: ${results.length} probes\n`);
