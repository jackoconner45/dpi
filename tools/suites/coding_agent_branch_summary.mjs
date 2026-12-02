// Golden values for branch summarization's decisions (core/compaction/branch-summarization.ts).
//
// The original is 398 lines. The recorded half is what a caller can observe without a provider: which
// entries a navigation collects, which messages survive the token budget, the prompt text, and how a
// model's answer becomes a result.
//
// The three decisions a plausible port gets wrong, each recorded:
//
//   * **The budget walk is newest-first.** A branch longer than the window keeps its recent end. A
//     port that filtered oldest-first would keep the branch's start and drop the part nearest the
//     return point.
//   * **A summary may exceed the budget, but only below 90%.** An existing `compaction` or
//     `branch_summary` is admitted even when it does not fit - unless the budget is already 90% spent.
//   * **File operations come from EVERY entry, including ones the budget dropped**, because file
//     tracking is cumulative context rather than the sum of what was sent.
//
// Usage: node tools/gen-golden.mjs coding_agent_branch_summary \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_branch_summary.json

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

const AT_MS = 1767323045678;
const at = () => new Date(AT_MS).toISOString();

/** A complete usage object. */
const cost = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 };
const fullUsage = (input, output) => ({
	input,
	output,
	cacheRead: 0,
	cacheWrite: 0,
	totalTokens: 0,
	cost,
});

const user = (text) => ({
	role: "user",
	content: [{ type: "text", text }],
	timestamp: AT_MS,
});

const assistant = (text) => ({
	role: "assistant",
	content: [{ type: "text", text }],
	provider: "anthropic",
	model: "claude-opus-4-7",
	api: "anthropic-messages",
	stopReason: "stop",
	usage: fullUsage(1, 1),
	timestamp: AT_MS,
});

const assistantWithTool = (name, args) => ({
	role: "assistant",
	content: [{ type: "toolCall", id: "t1", name, arguments: args }],
	provider: "anthropic",
	model: "claude-opus-4-7",
	api: "anthropic-messages",
	stopReason: "toolUse",
	usage: fullUsage(1, 1),
	timestamp: AT_MS,
});

const toolResult = (text) => ({
	role: "toolResult",
	toolCallId: "t1",
	toolName: "read",
	content: [{ type: "text", text }],
	isError: false,
	timestamp: AT_MS,
});

/** A message entry. */
const messageEntry = (id, message, parentId = null) => ({
	type: "message",
	id,
	parentId,
	timestamp: at(),
	message,
});

/** A branch-summary entry. */
const branchSummaryEntry = (id, summary, parentId, details, fromHook) => ({
	type: "branch_summary",
	id,
	parentId,
	timestamp: at(),
	fromId: "old",
	summary,
	...(details ? { details } : {}),
	...(fromHook === undefined ? {} : { fromHook }),
});

/** A compaction entry. */
const compactionEntry = (id, summary, tokensBefore, parentId) => ({
	type: "compaction",
	id,
	parentId,
	timestamp: at(),
	summary,
	firstKeptEntryId: "x",
	tokensBefore,
});

/** A state-only entry. */
const labelEntry = (id, parentId) => ({
	type: "label",
	id,
	parentId,
	timestamp: at(),
	targetId: parentId,
	label: "note",
});

/** The shape a `ReadonlySessionManager` has to expose for the collection. */
const sessionOf = (entries) => ({
	getBranch(leafId) {
		// Root-first path to `leafId`, by walking parents.
		const byId = new Map(entries.map((entry) => [entry.id, entry]));
		const path = [];
		let current = leafId;
		while (current) {
			const entry = byId.get(current);
			if (!entry) break;
			path.push(entry);
			current = entry.parentId;
		}
		return path.reverse();
	},
	getEntry(id) {
		return entries.find((entry) => entry.id === id);
	},
});

/** The text a message carries, whatever shape its role gives it. */
function textOf(message) {
	const content = message.content;
	if (typeof content === "string") return content;
	if (Array.isArray(content)) return content.map((block) => block?.text ?? "").join("");
	// A summary-shaped message carries its text under `summary`.
	if (typeof message.summary === "string") return message.summary;
	return "";
}

export async function generate() {
	const branch = await import(
		`${REPOSITORY_ROOT}/packages/coding-agent/src/core/compaction/branch-summarization.ts`
	);

	// ---------------------------------------------------------------------------------------------
	// Collection.
	// ---------------------------------------------------------------------------------------------

	// One trunk with two branches: a -> b -> c -> d (left) and a -> b -> c -> e (right).
	const tree = [
		messageEntry("a", user("root")),
		messageEntry("b", assistant("first"), "a"),
		messageEntry("c", user("second"), "b"),
		messageEntry("d", assistant("left"), "c"),
		messageEntry("e", assistant("right"), "c"),
	];

	const collection = [];
	for (const [name, oldLeaf, target] of [
		["sibling branches", "d", "e"],
		["ancestor", "d", "b"],
		["same position", "d", "d"],
		["no old position", null, "e"],
	]) {
		const result = branch.collectEntriesForBranchSummary(sessionOf(tree), oldLeaf, target);
		collection.push({
			name,
			oldLeaf,
			target,
			entryIds: result.entries.map((entry) => entry.id),
			commonAncestorId: result.commonAncestorId,
		});
	}

	// ---------------------------------------------------------------------------------------------
	// Preparation: the budget walk.
	// ---------------------------------------------------------------------------------------------

	const preparation = [];
	{
		/** Case builder: the entry ids kept, in order, and the tokens. */
		const run = (name, entries, tokenBudget) => {
			const result = branch.prepareBranchEntries(entries, tokenBudget);
			return {
				name,
				// The input, so the case is replayable: an answer without its input is not an oracle.
				entries,
				tokenBudget,
				// The roles and text of what was kept, in order, so the order itself is compared.
				messages: result.messages.map((message) => ({
					role: message.role,
					// The text a reader would see: string content as-is, a block array joined, and a
					// summary entry's own text. Recorded so the ORDER of what survived is compared.
					text: textOf(message),
				})),
				totalTokens: result.totalTokens,
				readFiles: [...result.fileOps.read].sort(),
				editedFiles: [...result.fileOps.edited].sort(),
			};
		};

		// No budget: everything is kept, chronological.
		preparation.push(
			run(
				"no budget",
				[
					messageEntry("a", user("one")),
					messageEntry("b", assistant("two"), "a"),
					messageEntry("c", user("three"), "b"),
				],
				0,
			),
		);

		// A tight budget: the newest end survives, not the oldest.
		preparation.push(
			run(
				"tight budget",
				[
					messageEntry("a", user("x".repeat(4000))),
					messageEntry("b", assistant("y".repeat(4000)), "a"),
					messageEntry("c", user("z".repeat(400)), "b"),
				],
				200,
			),
		);

		// A tool result is skipped: its content is already in the assistant's call.
		preparation.push(
			run(
				"tool result skipped",
				[
					messageEntry("a", user("go")),
					messageEntry("b", assistantWithTool("read", { path: "a.txt" }), "a"),
					messageEntry("c", toolResult("contents"), "b"),
				],
				0,
			),
		);

		// A state-only entry contributes nothing.
		preparation.push(
			run(
				"label skipped",
				[
					messageEntry("a", user("one")),
					labelEntry("l", "a"),
					messageEntry("b", assistant("two"), "l"),
				],
				0,
			),
		);

		// File operations from a nested summary are cumulative, even when its message is dropped.
		preparation.push(
			run(
				"nested summary file ops",
				[
					branchSummaryEntry("s", "old branch", null, {
						readFiles: ["/old/read.txt"],
						modifiedFiles: ["/old/edited.txt"],
					}),
					messageEntry("a", user("x".repeat(4000)), "s"),
				],
				100,
			),
		);

		// An extension-generated summary's details are NOT trusted.
		preparation.push(
			run(
				"extension summary details ignored",
				[
					branchSummaryEntry(
						"s",
						"hook branch",
						null,
						{ readFiles: ["/hook/read.txt"], modifiedFiles: [] },
						true,
					),
					messageEntry("a", user("x"), "s"),
				],
				0,
			),
		);

		// A summary is admitted past the budget below 90%.
		preparation.push(
			run(
				"summary admitted below 90%",
				[
					compactionEntry("k", "x".repeat(40000), 10000, null),
					messageEntry("a", user("y".repeat(4000)), "k"),
				],
				10000,
			),
		);
	}

	// ---------------------------------------------------------------------------------------------
	// The prompt.
	// ---------------------------------------------------------------------------------------------

	const prompts = [];
	{
		/**
		 * Drives `generateBranchSummary` with a stub stream, so the prompt recorded is what the original
		 * actually sent rather than a template read from its source.
		 */
		const capture = async (name, options) => {
			let captured;
			const streamFn = (_model, context) => {
				captured = context;
				const result = {
					role: "assistant",
					content: [{ type: "text", text: "THE BRANCH SUMMARY" }],
					provider: "anthropic",
					model: "claude-opus-4-7",
					stopReason: "stop",
					usage: fullUsage(5, 2),
					timestamp: AT_MS,
				};
				return { result: async () => result };
			};
			const answer = await branch.generateBranchSummary(
				[messageEntry("a", user("explored")), messageEntry("b", assistant("things"), "a")],
				{
					model: {
						id: "claude-opus-4-7",
						provider: "anthropic",
						api: "anthropic-messages",
						reasoning: true,
						contextWindow: 200000,
					},
					signal: new AbortController().signal,
					streamFn,
					...options,
				},
			);
			return {
				name,
				contextText: JSON.stringify(captured),
				summary: answer.summary ?? null,
				readFiles: answer.readFiles ?? null,
				modifiedFiles: answer.modifiedFiles ?? null,
				aborted: answer.aborted ?? false,
				error: answer.error ?? null,
			};
		};

		prompts.push(await capture("default", {}));
		prompts.push(await capture("custom appended", { customInstructions: "focus on the API" }));
		prompts.push(
			await capture("custom replaces", {
				customInstructions: "ONLY THIS",
				replaceInstructions: true,
			}),
		);
	}

	// ---------------------------------------------------------------------------------------------
	// Result assembly from a model answer.
	// ---------------------------------------------------------------------------------------------

	const results = [];
	{
		/** `generateBranchSummary` with a scripted response. */
		const withResponse = async (name, response) => {
			const streamFn = () => ({ result: async () => response });
			const answer = await branch.generateBranchSummary(
				[messageEntry("a", user("explored"))],
				{
					model: {
						id: "m",
						provider: "anthropic",
						api: "anthropic-messages",
						reasoning: false,
						contextWindow: 200000,
					},
					signal: new AbortController().signal,
					streamFn,
				},
			);
			return {
				name,
				aborted: answer.aborted ?? false,
				error: answer.error ?? null,
				hasSummary: typeof answer.summary === "string",
				summaryStartsWithPreamble: (answer.summary ?? "").startsWith(
					"The user explored a different conversation branch before returning here.",
				),
			};
		};

		const base = {
			role: "assistant",
			content: [{ type: "text", text: "S" }],
			provider: "anthropic",
			model: "m",
			usage: fullUsage(1, 1),
			timestamp: AT_MS,
		};
		results.push(await withResponse("aborted", { ...base, stopReason: "aborted" }));
		results.push(await withResponse("error", { ...base, stopReason: "error", errorMessage: "boom" }));
		results.push(await withResponse("length", { ...base, stopReason: "length" }));
		results.push(
			await withResponse("tool call", {
				...base,
				stopReason: "toolUse",
				content: [{ type: "toolCall", id: "t", name: "read", arguments: {} }],
			}),
		);
		results.push(await withResponse("normal", { ...base, stopReason: "stop" }));
	}

	// An empty branch: no messages to summarize.
	const emptyResult = await branch.generateBranchSummary([], {
		model: { id: "m", provider: "anthropic", api: "a", reasoning: false, contextWindow: 200000 },
		signal: new AbortController().signal,
		streamFn: () => {
			throw new Error("must not be called");
		},
	});

	return {
		generatedBy: "tools/suites/coding_agent_branch_summary.mjs",
		sources: ["packages/coding-agent/src/core/compaction/branch-summarization.ts"],
		atMs: AT_MS,
		collection,
		preparation,
		prompts,
		results,
		emptySummary: emptyResult.summary ?? null,
		preamble: branch.BRANCH_SUMMARY_PREAMBLE ?? null,
	};
}
