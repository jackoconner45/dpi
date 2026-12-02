// Golden values for the `vitest-evals` normalizers `packages/evals/src/harness.ts` calls, and for the
// harness pure-data decisions that are reachable without building the workspace.
//
// `harness.ts` imports `@earendil-works/pi-coding-agent`, which publishes no `source` condition, so
// importing it here would need a built `pi-ai`/`pi-coding-agent` `dist/`. What can be recorded from
// the real code without a build is the `vitest-evals` half the harness hands its results to:
// `normalizeRecord`, `toJsonValue`, `normalizeMetadata` and `normalizeHarnessRun`, which the Rust
// port mirrors in `crates/dpi-evals/src/harness.rs`.
//
// Run: node tools/suites/evals_harness.mjs crates/dpi-evals/tests/fixtures/evals_harness.json

import { pathToFileURL } from "node:url";

async function generate() {
	const normalizers = await import("/home/malachi/pi/node_modules/vitest-evals/dist/harness.mjs");

	function attempt(body) {
		try {
			return { ok: true, value: body() ?? null };
		} catch (error) {
			return { ok: false, error: { name: error.name, message: error.message } };
		}
	}

	const fixture = {};

	// `normalizeRecord` and `toJsonValue` on object values, including the JS-only `undefined` entries it
	// drops. Non-object inputs are not recorded: `toJsonValue`'s cycle `WeakSet` rejects a primitive,
	// so the original fails on them and the port's total behaviour has no counterpart to compare.
	fixture.normalize_record = [
		{ name: "plain", value: { a: 1, b: "two", c: true, d: null } },
		{ name: "nested", value: { list: [1, { deep: { deeper: "x" } }], map: { k: [true] } } },
		{ name: "empty", value: {} },
		{
			name: "with_undefined",
			value: { keep: 1, drop: undefined, list: [1, undefined, null], nested: { gone: undefined } },
		},
	].map(({ name, value }) => ({
		name,
		value: JSON.parse(JSON.stringify(value ?? null)),
		normalized: normalizers.normalizeRecord(value),
		json: normalizers.toJsonValue(value),
		metadata: normalizers.normalizeMetadata ? normalizers.normalizeMetadata(value) ?? null : null,
	}));

	// `normalizeHarnessRun`: a simple result (output/events/usage) becomes a full run; the refusals
	// keep the framework's message.
	fixture.normalize_harness_run = [
		{
			name: "simple",
			input: "prompt",
			result: {
				output: "answer",
				events: [
					{ type: "message", role: "user", content: "prompt" },
					{ type: "message", role: "assistant", content: "answer" },
					{
						type: "tool_call",
						id: "call_1",
						name: "read",
						arguments: { path: "/work/a.txt" },
					},
					{
						type: "tool_result",
						toolCallId: "call_1",
						name: "read",
						content: "A",
					},
				],
				metadata: { systemPromptSha256: "abc" },
				usage: {
					provider: "openai-codex",
					model: "gpt-5.6-sol",
					inputTokens: 10,
					outputTokens: 20,
					totalTokens: 30,
					toolCalls: 2,
					metadata: { cacheReadTokens: 2, cacheWriteTokens: 1, estimatedCostUsd: 0.01 },
				},
				errors: [],
				timings: { totalMs: 1234.5 },
				artifacts: { runId: "session-1" },
			},
		},
		{
			name: "with_errors",
			input: [{ type: "prompt", content: "one" }, { type: "reload" }, { type: "prompt", content: "two" }],
			result: {
				output: "",
				events: [{ type: "message", role: "user", content: "one" }],
				usage: { provider: "p", model: "m" },
				// A harness error after normalization: an object, which is what the port's
				// `Vec<JsonObject>` holds. A thrown `Error` would be recorded as `{}` by JSON.
				errors: [{ type: "Error", message: "boom" }],
			},
		},
		{
			name: "no_events",
			input: "prompt",
			result: { output: "x", events: [] },
		},
		{
			name: "top_level_tool_calls",
			input: "prompt",
			result: {
				output: "x",
				events: [{ type: "message", role: "user", content: "p" }],
				// Any top-level `toolCalls` is refused; the port types it as a list, so the case holds one.
				toolCalls: [{ name: "read" }],
			},
		},
	].map(({ name, input, result }) => ({
		name,
		input,
		result: JSON.parse(JSON.stringify(result)),
		run: attempt(() => normalizers.normalizeHarnessRun(input, result)),
	}));

	return fixture;
}

async function main() {
	const { writeFileSync } = await import("node:fs");
	const result = await generate();
	writeFileSync(process.argv[2] ?? "/dev/stdout", `${JSON.stringify(result, null, "\t")}\n`);
	console.error(`evals_harness: ${JSON.stringify(result).length} bytes`);
}

if (process.argv[1] !== undefined && import.meta.url === pathToFileURL(process.argv[1]).href) await main();

export { generate };
