// Golden values for the nested-call record (core/nested-tool-calls.ts) and the session export.
//
// Two modules, and each has one decision that is easy to get wrong and observable:
//
//   1. **The record is bounded.** A codemode script may call tools in a loop and the record travels in
//      the transcript, so arguments past a per-call or total size are replaced by their *byte count*,
//      calls past 256 are dropped, and `complete` is false when either happened - or when a call never
//      finished. A silent truncation is the failure mode, so the recorded cases walk each limit.
//   2. **The export re-chains `parentId`.** An exported file's header is new, so its first entry is the
//      root; copying the live session's parent links would reference entries the export does not hold.
//
// Usage: node tools/gen-golden.mjs coding_agent_nested_calls \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_nested_calls.json

import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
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

/** A fixed instant, so a recorded duration is reproducible. */
const AT = "2026-01-02T03:04:05.678Z";
const AT_MS = new Date(AT).getTime();

export async function generate() {
	const { NestedCallRecorder, NESTED_CALL_LIMITS } = await import(
		`${REPOSITORY_ROOT}/packages/coding-agent/src/core/nested-tool-calls.ts`
	);
	const { serializeSessionBranch } = await import(
		`${REPOSITORY_ROOT}/packages/coding-agent/src/core/session-export.ts`
	);
	const { SessionManager } = await import(
		`${REPOSITORY_ROOT}/packages/coding-agent/src/core/session-manager.ts`
	);

	/** An `AgentToolCall` of the shape the recorder reads. */
	const call = (id, name, args) => ({ type: "toolCall", id, name, arguments: args });

	/** One recorder case: a scripted sequence, and the record it leaves. */
	const recordCase = (name, drive) => {
		const recorder = new NestedCallRecorder();
		const result = drive(recorder);
		return {
			name,
			// The record as `JSON.stringify` writes it, or `null` when the recorder answered none.
			snapshot: recorder.snapshot() ?? null,
			totalUsage: recorder.totalUsage ?? null,
			...result,
		};
	};

	const cases = [];

	// No nested call at all: the summary is absent, not an empty record. A `nestedCalls: { calls: [] }`
	// would tell a reader a codemode script ran and called nothing.
	cases.push(recordCase("none", () => ({})));

	// One call that succeeds.
	cases.push(
		recordCase("one-ok", (recorder) => {
			const record = recorder.start(call("c1/1", "read", { path: "a.txt" }));
			recorder.finish(record, false, "");
			return {};
		}),
	);

	// One call that fails, with an error text.
	cases.push(
		recordCase("one-error", (recorder) => {
			const record = recorder.start(call("c1/1", "bash", { command: "false" }));
			recorder.finish(record, true, "exit code 1: not found");
			return {};
		}),
	);

	// An error text longer than the limit is cut, and the cut is to the exact limit.
	cases.push(
		recordCase("error-truncated", (recorder) => {
			const record = recorder.start(call("c1/1", "bash", { command: "x" }));
			recorder.finish(record, true, "e".repeat(NESTED_CALL_LIMITS.maxErrorChars + 50));
			return {};
		}),
	);

	// A call that never finished: the record is present and `complete` is false, because a reader must
	// not treat a partial record as the whole one.
	cases.push(
		recordCase("unfinished", (recorder) => {
			recorder.start(call("c1/1", "read", { path: "a.txt" }));
			return {};
		}),
	);

	// Arguments over the per-call limit are replaced by their byte count.
	cases.push(
		recordCase("per-call-limit", (recorder) => {
			const big = "x".repeat(NESTED_CALL_LIMITS.maxArgumentBytesPerCall + 100);
			const record = recorder.start(call("c1/1", "write", { content: big }));
			recorder.finish(record, false, "");
			return {};
		}),
	);

	// Arguments within the per-call limit but past the total limit: the first is kept, the rest are
	// replaced by their size, and the record says so.
	cases.push(
		recordCase("total-limit", (recorder) => {
			const chunk = "y".repeat(12 * 1024);
			for (let index = 0; index < 4; index += 1) {
				const record = recorder.start(call(`c1/${index + 1}`, "write", { content: chunk }));
				recorder.finish(record, false, "");
			}
			return {};
		}),
	);

	// More calls than the count allows: the first 256 are recorded and the rest dropped.
	cases.push(
		recordCase("count-limit", (recorder) => {
			for (let index = 0; index <= NESTED_CALL_LIMITS.maxCalls; index += 1) {
				const record = recorder.start(call(`c1/${index + 1}`, "read", { path: "a" }));
				recorder.finish(record, false, "");
			}
			return { recordedCalls: recorder.snapshot()?.calls.length };
		}),
	);

	// Usage is summed with `combineUsage`, and a dropped call's usage still counts: a nested result is
	// not persisted, so the total is the only place its cost appears.
	cases.push(
		recordCase("usage", (recorder) => {
			const usage = (input) => ({
				input,
				output: 2,
				cacheRead: 3,
				cacheWrite: 4,
				totalTokens: input + 9,
				cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
			});
			const first = recorder.start(call("c1/1", "read", {}));
			recorder.finish(first, false, "");
			recorder.addUsage(usage(10));
			const second = recorder.start(call("c1/2", "read", {}));
			recorder.finish(second, false, "");
			recorder.addUsage(usage(20));
			return {};
		}),
	);

	// ---------------------------------------------------------------------------------------------
	// The export.
	// ---------------------------------------------------------------------------------------------

	const root = mkdtempSync(join(tmpdir(), "pi-export-oracle-"));
	const exportCase = (name, drive) => {
		const dir = join(root, name);
		const manager = SessionManager.create("/tmp/pi-oracle-project", dir, { id: "export-session" });
		const trailing = drive(manager);
		const text = serializeSessionBranch(manager, trailing);
		return {
			name,
			// The exact file, with the generated ids and stamps normalized to positional markers, which
			// is the same normalization the session-store fixture uses.
			text: normalizeText(text),
			lines: normalizeText(text)
				.split("\n")
				.filter((line) => line.length > 0)
				.map((line) => JSON.parse(line)),
		};
	};

	const exports = [
		// An empty session: just the header.
		exportCase("empty", () => undefined),
		// A conversation: the header, then its entries re-chained from the header.
		exportCase("conversation", (manager) => {
			manager.appendMessage({ role: "user", content: [{ type: "text", text: "hi" }], timestamp: AT_MS });
			manager.appendModelChange("anthropic", "claude-opus-4-7");
			manager.appendMessage({
				role: "assistant",
				content: [{ type: "text", text: "hello" }],
				provider: "anthropic",
				model: "claude-opus-4-7",
				timestamp: AT_MS,
			});
			return undefined;
		}),
		// A branch: the export is the branch at the leaf, not the whole file.
		exportCase("branch", (manager) => {
			const first = manager.appendMessage({
				role: "user",
				content: [{ type: "text", text: "first" }],
				timestamp: AT_MS,
			});
			manager.appendMessage({
				role: "assistant",
				content: [{ type: "text", text: "abandoned" }],
				provider: "anthropic",
				model: "claude-opus-4-7",
				timestamp: AT_MS,
			});
			manager.branch(first);
			manager.appendMessage({
				role: "user",
				content: [{ type: "text", text: "second branch" }],
				timestamp: AT_MS,
			});
			return undefined;
		}),
		// The trailing-entries hook: the extra records are appended after the branch, chained to its
		// last entry, and carry the export's timestamp.
		exportCase("trailing", (manager) => {
			manager.appendMessage({ role: "user", content: [{ type: "text", text: "hi" }], timestamp: AT_MS });
			return (parentId, timestamp) => [
				{ type: "custom", id: "trailing-1", parentId, timestamp, customType: "export", data: { n: 1 } },
			];
		}),
	];

	// A real write: the file the exporter chose, and its name.
	const writeDir = join(root, "write");
	const writeManager = SessionManager.create("/tmp/pi-oracle-project", writeDir, { id: "export-session" });
	writeManager.appendMessage({ role: "user", content: [{ type: "text", text: "hi" }], timestamp: AT_MS });
	const { exportSessionToJsonl } = await import(
		`${REPOSITORY_ROOT}/packages/coding-agent/src/core/session-export.ts`
	);
	const writtenPath = exportSessionToJsonl(writeManager, join(writeDir, "out.jsonl"));
	const written = readFileSync(writtenPath, "utf8");

	rmSync(root, { recursive: true, force: true });

	return {
		generatedBy: "tools/suites/coding_agent_nested_calls.mjs",
		sources: [
			"packages/coding-agent/src/core/nested-tool-calls.ts",
			"packages/coding-agent/src/core/session-export.ts",
		],
		at: AT,
		atMs: AT_MS,
		limits: {
			maxCalls: NESTED_CALL_LIMITS.maxCalls,
			maxArgumentBytesPerCall: NESTED_CALL_LIMITS.maxArgumentBytesPerCall,
			maxArgumentBytesTotal: NESTED_CALL_LIMITS.maxArgumentBytesTotal,
			maxErrorChars: NESTED_CALL_LIMITS.maxErrorChars,
		},
		cases,
		exports,
		written: {
			endsWithJsonl: writtenPath.endsWith(".jsonl"),
			// The chosen name is the caller's, so the recorded fact is which name won.
			isCallerChosen: writtenPath.endsWith("out.jsonl"),
			text: normalizeText(written),
		},
	};
}

/**
 * Marks every generated id positionally, in first-sighting order.
 *
 * Entry timestamps collapse to one marker rather than being marked positionally. The original stamps an
 * entry with the wall clock at append time, so two entries recorded in the same millisecond share a
 * string and two recorded a millisecond apart do not - which means the *grouping* of stamps in a
 * recorded file is an artifact of how fast the recording ran, not a behaviour. Pinning it would make
 * this fixture flaky and would assert something `session-export.ts` does not decide. What it does
 * decide, and what this fixture is for, is the `parentId` re-chaining.
 */
function normalizeText(text) {
	const ids = new Map();
	const mark = (map, value, prefix) => {
		if (!map.has(value)) map.set(value, `${prefix}${map.size}>`);
		return map.get(value);
	};
	const lines = text.split("\n").filter((line) => line.length > 0);
	const parsed = lines.map((line) => JSON.parse(line));
	for (const entry of parsed) {
		if (entry.type !== "session" && typeof entry.id === "string") mark(ids, entry.id, "<id");
	}
	const out = parsed.map((entry) => {
		const normalized = {};
		for (const [key, value] of Object.entries(entry)) {
			if (key === "id") normalized.id = entry.type === "session" ? "<session>" : mark(ids, value, "<id");
			else if (key === "parentId") normalized.parentId = value === null ? null : mark(ids, value, "<id");
			else if (key === "timestamp") normalized.timestamp = "<ts>";
			else normalized[key] = value;
		}
		return JSON.stringify(normalized);
	});
	return out.join("\n") + "\n";
}
