// Golden values for the session store (core/session-manager.ts).
//
// The store's behaviour splits into two halves, and this suite records both:
//
//   1. **The pure context builders** - `buildSessionPath`, `buildContextEntries`,
//      `buildSessionProjection`, `sessionEntryToContextMessages` and `projectContextEntry`. These take
//      entries and answer what a model is shown, so they are recorded as the exact message list and
//      the resolved thinking level and model. The compaction cases are the point: a compaction keeps
//      the newest one only, an older retained one contributes nothing, a system message inside the
//      kept range is skipped, and an entry before `firstKeptEntryId` is omitted.
//   2. **The store's file behaviour** - a real `SessionManager` writing to a temp directory. The
//      recorded expectations are the file's exact lines, because that is what a later Pi reads: the
//      entry order, the member order `JSON.stringify` writes, the parent links, and the lazy first
//      write (a session with no user or assistant message has no file).
//
// Every expectation comes from running the original, including the ids: a real store generates them
// with `randomUUID`/`uuidv7`, so the recorded file is normalized by replacing every generated id with
// a positional marker (`"<id0>"`, `"<id1>"`, ...), its timestamp with `"<ts>"`, and its parent link
// with `"<parentN>"`. The Rust test applies the same normalization with its `FixedSessionClock`, so
// the comparison is of structure and content, never of a random value.
//
// Usage: node tools/gen-golden.mjs coding_agent_session_manager \
//   crates/dpi-coding-agent/tests/fixtures/coding_agent_session_manager.json

import { existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";

const REPOSITORY_ROOT = "/home/malachi/pi";

// A source checkout has no `dist/`, so every workspace package resolves to its source entry point.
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

/** A fixed instant, so every derived timestamp is reproducible. */
const AT = "2026-01-02T03:04:05.678Z";
const AT_MS = new Date(AT).getTime();

/**
 * Replaces every generated id, timestamp and parent link with a positional marker.
 *
 * Applied to the recorded file lines, so the Rust side can compare a real store's output without
 * agreeing on a random value. A marker appears in order of first sighting, which is the order the
 * entries were appended.
 */
function normalize(entries) {
	const ids = new Map();
	const mark = (map, value, prefix) => {
		if (!map.has(value)) map.set(value, `${prefix}${map.size}>`);
		return map.get(value);
	};
	const idOf = (value) => (value === null || value === undefined ? value : mark(ids, value, "<id"));

	// Ids first, in first-sighting order, so the numbering is the append order. `normalize` is called
	// on the file's lines, so the header's own id is marked too.
	for (const entry of entries) {
		if (entry.type !== "session" && typeof entry.id === "string") idOf(entry.id);
	}

	return entries.map((entry) => {
		const out = {};
		for (const [key, value] of Object.entries(entry)) {
			if (key === "id" && entry.type !== "session") {
				out.id = idOf(value);
			} else if (key === "id") {
				out.id = "<session>";
			} else if (key === "parentId") {
				out.parentId = value === null ? null : idOf(value);
			} else if (key === "timestamp") {
				// Every store timestamp is the same instant in the suite, because a real store reads the
				// clock and the suite runs inside one millisecond. A positional marker would then depend
				// on how many distinct wall-clock milliseconds the run happened to cross, which is not a
				// property of the port - so a store stamp is marked by *role*: the header's is
				// `<ts-header>`, the entry stamps are all `<ts-entry>`.
				out.timestamp = entry.type === "session" ? "<ts-header>" : "<ts-entry>";
			} else if (key === "firstKeptEntryId" && typeof value === "string") {
				out.firstKeptEntryId = idOf(value);
			} else if (key === "targetId" && typeof value === "string") {
				out.targetId = idOf(value);
			} else if (value && typeof value === "object" && !Array.isArray(value)) {
				// One level of nesting, which covers a message's own `timestamp`.
				const nested = {};
				for (const [nestedKey, nestedValue] of Object.entries(value)) {
					nested[nestedKey] = nestedValue;
				}
				out[key] = nested;
			} else {
				out[key] = value;
			}
		}
		return out;
	});
}

/** The message roles and the text each contributes, which is what a replay is compared against. */
function projectMessages(messages) {
	return messages.map((message) => {
		const content = message.content;
		let text = "";
		if (typeof content === "string") {
			text = content;
		} else if (Array.isArray(content)) {
			text = content
				.filter((block) => block && block.type === "text")
				.map((block) => block.text)
				.join(" ");
		}
		const out = { role: message.role };
		if (text) out.text = text;
		if (typeof message.summary === "string") out.summary = message.summary;
		if (typeof message.customType === "string") out.customType = message.customType;
		if (message.display !== undefined) out.display = message.display;
		return out;
	});
}

/** One user message entry, as the store builds it. */
function userEntry(id, parentId, text) {
	return {
		type: "message",
		id,
		parentId,
		timestamp: AT,
		message: {
			role: "user",
			content: [{ type: "text", text }],
			timestamp: AT_MS,
		},
	};
}

/** One assistant message entry. */
function assistantEntry(id, parentId, text, provider = "anthropic", model = "claude-opus-4-7") {
	return {
		type: "message",
		id,
		parentId,
		timestamp: AT,
		message: {
			role: "assistant",
			content: [{ type: "text", text }],
			provider,
			model,
			timestamp: AT_MS,
		},
	};
}

/** A thinking-level entry. */
function thinkingEntry(id, parentId, level) {
	return { type: "thinking_level_change", id, parentId, timestamp: AT, thinkingLevel: level };
}

/** A model-change entry. */
function modelEntry(id, parentId, provider, modelId) {
	return { type: "model_change", id, parentId, timestamp: AT, provider, modelId };
}

/** A compaction entry. */
function compactionEntry(id, parentId, summary, firstKeptEntryId, tokensBefore) {
	return {
		type: "compaction",
		id,
		parentId,
		timestamp: AT,
		summary,
		firstKeptEntryId,
		tokensBefore,
	};
}

/** A custom_message entry, which does reach the model. */
function customMessageEntry(id, parentId, customType, content, display) {
	return {
		type: "custom_message",
		id,
		parentId,
		timestamp: AT,
		customType,
		content,
		display,
	};
}

/** A context_edit entry: `null` omits the target, a value replaces its content. */
function contextEditEntry(id, parentId, targetId, replacement) {
	return { type: "context_edit", id, parentId, timestamp: AT, targetId, replacement };
}

/** A branch_summary entry. */
function branchSummaryEntry(id, parentId, fromId, summary) {
	return { type: "branch_summary", id, parentId, timestamp: AT, fromId, summary };
}

/** A `custom` entry, which reaches no request. */
function customEntry(id, parentId, customType, data) {
	return { type: "custom", id, parentId, timestamp: AT, customType, data };
}

/** A label entry. */
function labelEntry(id, parentId, targetId, label) {
	return { type: "label", id, parentId, timestamp: AT, targetId, label };
}

export async function generate() {
	const mod = await import(
		`${REPOSITORY_ROOT}/packages/coding-agent/src/core/session-manager.ts`
	);
	const {
		buildContextEntries,
		buildSessionProjection,
		buildSessionContext,
		sessionEntryToContextMessages,
		projectContextEntry,
		parseSessionEntries,
		getLatestCompactionEntry,
		migrateSessionEntries,
		assertValidSessionId,
		SessionManager,
		CURRENT_SESSION_VERSION,
	} = mod;

	// ---------------------------------------------------------------------------------------------
	// 1. The pure context builders.
	// ---------------------------------------------------------------------------------------------

	const u1 = userEntry("e1", null, "first question");
	const a1 = assistantEntry("e2", "e1", "first answer");
	const u2 = userEntry("e3", "e2", "second question");
	const a2 = assistantEntry("e4", "e3", "second answer", "openai", "gpt-5");

	/** One builder case: the entries, the leaf, and every pure answer. */
	const projectionCase = (name, entries, leafId) => ({
		name,
		// The entries themselves, so the Rust test drives the same input the original did rather than
		// rebuilding it from a reading of the case.
		caseEntries: entries,
		leafId: leafId ?? null,
		entryCount: entries.length,
		contextIds: buildContextEntries(entries, leafId).map((entry) => entry.id),
		projection: projectMessages(buildSessionProjection(entries, leafId).messages),
		thinkingLevel: buildSessionProjection(entries, leafId).thinkingLevel,
		model: buildSessionProjection(entries, leafId).model,
		context: projectMessages(buildSessionContext(entries, leafId).messages),
	});

	const cases = [];

	// A linear session: the path is the whole branch and nothing is dropped.
	cases.push(projectionCase("linear", [u1, a1, u2, a2], "e4"));
	// The same session read at an earlier leaf: the path stops there.
	cases.push(projectionCase("linear-at-middle", [u1, a1, u2, a2], "e2"));
	// A branch: `e5` is a second child of `e1`, so reading at it drops `e2..e4`.
	const e5 = userEntry("e5", "e1", "a different second question");
	cases.push(projectionCase("branched", [u1, a1, u2, a2, e5], "e5"));
	// A branch with no leaf given reads the last entry, which is `e5`.
	cases.push(projectionCase("branched-default-leaf", [u1, a1, u2, a2, e5], undefined));

	// Thinking and model changes on the path.
	const thinking = thinkingEntry("t1", "e4", "high");
	const model = modelEntry("m1", "t1", "berry", "some-model");
	cases.push(projectionCase("with-state", [u1, a1, u2, a2, thinking, model], "m1"));
	// An assistant message's own provider and model count as a model record when no change follows.
	cases.push(projectionCase("model-from-assistant", [u1, a1, u2, a2], "e4"));

	// A compaction: the summary replaces everything before `firstKeptEntryId`.
	const compaction1 = compactionEntry("c1", "e4", "we discussed two questions", "e3", 1234);
	const u3 = userEntry("e6", "c1", "third question");
	cases.push(projectionCase("compacted", [u1, a1, u2, a2, compaction1, u3], "e6"));

	// The case the note exists for: an *older* compaction retained inside a newer one's kept range
	// must contribute nothing. `c1` sits after `e3`, and `c2` keeps `e2`, so the retained range
	// includes `c1`.
	const compaction2 = compactionEntry("c2", "e6", "everything so far", "e2", 4321);
	cases.push(
		projectionCase(
			"older-compaction-in-range",
			[u1, a1, u2, a2, compaction1, u3, compaction2],
			"c2",
		),
	);

	// A system message inside the retained range is skipped: the compaction's own systemMessage is
	// the prompt state at the boundary.
	const systemEntry = {
		type: "message",
		id: "s1",
		parentId: "e2",
		timestamp: AT,
		message: { role: "system", content: "you are a coding agent", timestamp: AT_MS },
	};
	const compaction3 = compactionEntry("c3", "s1", "summary", "e2", 99);
	cases.push(projectionCase("system-skipped", [u1, a1, systemEntry, compaction3], "c3"));

	// A compaction's own systemMessage is contributed before its summary.
	const withSystem = {
		...compactionEntry("c4", "e4", "summary", "c4", 10),
		systemMessage: { role: "system", content: "prompt at the boundary", timestamp: AT_MS },
	};
	cases.push(projectionCase("compaction-with-system", [u1, a1, withSystem], "c4"));

	// A custom message reaches the model as a user-visible entry.
	const custom1 = customMessageEntry("x1", "e4", "artifact", "an injected note", true);
	cases.push(projectionCase("custom-message", [u1, a1, custom1], "x1"));
	// A custom message with block content, the `string | blocks` union's other arm.
	const custom2 = customMessageEntry(
		"x2",
		"e4",
		"artifact",
		[{ type: "text", text: "block content" }],
		false,
	);
	cases.push(projectionCase("custom-message-blocks", [u1, a1, custom2], "x2"));

	// A branch summary reaches the model.
	const branch = branchSummaryEntry("b1", "e4", "e1", "the branch we left");
	cases.push(projectionCase("branch-summary", [u1, a1, branch], "b1"));

	// A plain `custom` entry reaches no request.
	const plainCustom = customEntry("k1", "e4", "state", { whatever: 1 });
	cases.push(projectionCase("custom-entry-dropped", [u1, a1, plainCustom], "k1"));

	// A label entry reaches no request.
	const label = labelEntry("l1", "e4", "e1", "bookmark");
	cases.push(projectionCase("label-dropped", [u1, a1, label], "l1"));

	// ---------------------------------------------------------------------------------------------
	// 2. Context edits.
	// ---------------------------------------------------------------------------------------------

	const edits = {
		// Replacing a user message's string content keeps the string, which the type admits.
		replaceUser: projectMessages(
			projectContextEntry(u1, contextEditEntry("q1", "e1", "e1", { content: "edited question" })),
		),
		// Replacing an assistant message's string content wraps it in one text block, because that
		// role requires blocks.
		replaceAssistantString: projectMessages(
			projectContextEntry(a1, contextEditEntry("q2", "e2", "e2", { content: "edited answer" })),
		),
		// A `null` replacement omits the entry from model context.
		omit: projectMessages(
			projectContextEntry(u1, contextEditEntry("q3", "e1", "e1", null)),
		),
		// No edit at all leaves the entry alone.
		noEdit: projectMessages(projectContextEntry(u1, undefined)),
		// An assistant edit with block content passes through.
		replaceAssistantBlocks: projectMessages(
			projectContextEntry(
				a1,
				contextEditEntry("q4", "e2", "e2", { content: [{ type: "text", text: "replaced" }] }),
			),
		),
	};

	// ---------------------------------------------------------------------------------------------
	// 3. Entry conversion, per kind.
	// ---------------------------------------------------------------------------------------------

	const conversion = {
		user: projectMessages(sessionEntryToContextMessages(u1)),
		assistant: projectMessages(sessionEntryToContextMessages(a1)),
		customMessage: projectMessages(sessionEntryToContextMessages(custom1)),
		branchSummary: projectMessages(sessionEntryToContextMessages(branch)),
		compaction: projectMessages(sessionEntryToContextMessages(compaction1)),
		plainCustom: projectMessages(sessionEntryToContextMessages(plainCustom)),
		label: projectMessages(sessionEntryToContextMessages(label)),
		thinking: projectMessages(sessionEntryToContextMessages(thinkingEntry("z1", null, "low"))),
		// The repair a load performs: a message with no content gets an empty body, because a session
		// file is parsed without validation. These are the two branches that exist only for that.
		nullContentSystem: projectMessages(
			sessionEntryToContextMessages({
				type: "message",
				id: "n1",
				parentId: null,
				timestamp: AT,
				message: { role: "system", content: null },
			}),
		),
		nullContentUser: projectMessages(
			sessionEntryToContextMessages({
				type: "message",
				id: "n2",
				parentId: null,
				timestamp: AT,
				message: { role: "user", content: null },
			}),
		),
	};

	// ---------------------------------------------------------------------------------------------
	// 4. The parser and the latest compaction.
	// ---------------------------------------------------------------------------------------------

	const fileText = [u1, a1, compaction1, u2].map((entry) => JSON.stringify(entry)).join("\n");
	const parsed = parseSessionEntries(fileText);
	const parser = {
		entryTypes: parsed.map((entry) => entry.type),
		// A malformed line is skipped rather than failing the file, which is what lets a truncated
		// last line (a crash mid-write) still load.
		skipsMalformed: parseSessionEntries(`${JSON.stringify(u1)}\n{not json\n${JSON.stringify(a1)}`)
			.map((entry) => entry.type),
		// A blank line is skipped.
		skipsBlank: parseSessionEntries(`${JSON.stringify(u1)}\n\n\n${JSON.stringify(a1)}`).map(
			(entry) => entry.type,
		),
		latestCompaction: getLatestCompactionEntry([u1, compaction1, u2, compaction2])?.id,
		noCompaction: getLatestCompactionEntry([u1, a1]),
	};

	// ---------------------------------------------------------------------------------------------
	// 5. Session id validation.
	// ---------------------------------------------------------------------------------------------

	const idCases = [
		"abc",
		"a",
		"a1",
		"a-b_c.d",
		"a-",
		"-a",
		"",
		"a b",
		"a/b",
		"0abc",
		"abc9",
		"a..b",
		".a",
		"a.",
	];
	const ids = idCases.map((id) => {
		try {
			assertValidSessionId(id);
			return { id, valid: true };
		} catch (error) {
			return { id, valid: false, message: error.message };
		}
	});

	// ---------------------------------------------------------------------------------------------
	// 6. Migrations.
	// ---------------------------------------------------------------------------------------------

	// A v1 file: no version, no ids, and a compaction that names its kept entry by index.
	const v1 = [
		{ type: "session", id: "s", timestamp: AT, cwd: "/tmp/p" },
		{ type: "message", timestamp: AT, message: { role: "user", content: "hi", timestamp: AT_MS } },
		{ type: "message", timestamp: AT, message: { role: "assistant", content: [], timestamp: AT_MS } },
		{
			type: "compaction",
			timestamp: AT,
			summary: "s",
			firstKeptEntryId: "x",
			firstKeptEntryIndex: 1,
			tokensBefore: 5,
			// A v2 message entry whose role must be renamed by the v2 -> v3 step.
		},
		{
			type: "message",
			timestamp: AT,
			message: { role: "hookMessage", customType: "t", content: "c", display: true, timestamp: AT_MS },
		},
	];
	migrateSessionEntries(v1);
	const migration = normalize(v1);

	// ---------------------------------------------------------------------------------------------
	// 7. A real store writing a real file.
	// ---------------------------------------------------------------------------------------------

	const root = mkdtempSync(join(tmpdir(), "pi-session-oracle-"));
	const storeCase = (name, drive) => {
		const dir = join(root, name);
		const cwd = "/tmp/pi-oracle-project";
		const manager = SessionManager.create(cwd, dir, { id: "oracle-session" });
		const result = drive(manager);
		const files = existsSync(dir) ? readdirSync(dir) : [];
		const file = files.find((candidate) => candidate.endsWith(".jsonl"));
		let lines = [];
		if (file) {
			lines = readFileSync(join(dir, file), "utf8")
				.split("\n")
				.filter((line) => line.length > 0)
				.map((line) => JSON.parse(line));
		}
		return {
			name,
			fileNameFacts: {
				hasFile: file !== undefined,
				// The name is `<ISO with : and . as ->_<id>.jsonl`, so the facts that are not random
				// are the shape and the id.
				endsWithJsonl: file ? file.endsWith(".jsonl") : false,
				containsSessionId: file ? file.includes("oracle-session") : false,
				startsWithIsoShape: file ? /^\d{4}-\d{2}-\d{2}T\d{2}-\d{2}-\d{2}-\d{3}Z_/.test(file) : false,
			},
			lines: normalize(lines),
			sessionId: manager.getSessionId(),
			sessionFileFacts: {
				hasFile: manager.getSessionFile() !== undefined,
			},
			isPersisted: manager.isPersisted(),
			leafId: manager.getLeafId(),
			entryCount: manager.getEntryCount(),
			entryTypes: manager.getEntries().map((entry) => entry.type),
			projection: projectMessages(manager.buildSessionProjection().messages),
			thinkingLevel: manager.buildSessionProjection().thinkingLevel,
			model: manager.buildSessionProjection().model,
			sessionName: manager.getSessionName(),
			header: manager.getHeader(),
			...result,
		};
	};

	const stores = [];

	// A session with no conversation leaves no file behind: setup entries stay in memory.
	stores.push(
		storeCase("setup-only", (manager) => {
			manager.appendModelChange("anthropic", "claude-opus-4-7");
			manager.appendThinkingLevelChange("high");
			return { labels: [], branches: [] };
		}),
	);

	// The first user message creates the file, and the header holds the session id and cwd.
	stores.push(
		storeCase("first-message-creates-file", (manager) => {
			manager.appendMessage({ role: "user", content: [{ type: "text", text: "hello" }], timestamp: AT_MS });
			return { labels: [], branches: [] };
		}),
	);

	// A full session: two turns, a label, a name, a custom entry, and a thinking change.
	stores.push(
		storeCase("full-session", (manager) => {
			const first = manager.appendMessage({
				role: "user",
				content: [{ type: "text", text: "first" }],
				timestamp: AT_MS,
			});
			manager.appendModelChange("anthropic", "claude-opus-4-7");
			manager.appendMessage({
				role: "assistant",
				content: [{ type: "text", text: "reply" }],
				provider: "anthropic",
				model: "claude-opus-4-7",
				timestamp: AT_MS,
			});
			manager.appendThinkingLevelChange("max");
			manager.appendLabelChange(first, "start");
			manager.appendSessionInfo("my session");
			manager.appendCustomEntry("state", { n: 1 });
			manager.appendCustomMessageEntry("note", "injected", true, { d: 1 });
			manager.appendUsage(
				"cache_warm",
				"anthropic",
				"claude-opus-4-7",
				{
					input: 10,
					output: 5,
					cacheRead: 1,
					cacheWrite: 0,
					totalTokens: 16,
					cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
				},
				"a note",
			);
			return {
				labels: [manager.getLabel(first)],
				branches: [manager.getBranch().map((entry) => entry.type)],
			};
		}),
	);

	// Branching: a second child of the first user message, read at both leaves.
	stores.push(
		storeCase("branching", (manager) => {
			const first = manager.appendMessage({
				role: "user",
				content: [{ type: "text", text: "first" }],
				timestamp: AT_MS,
			});
			manager.appendMessage({
				role: "assistant",
				content: [{ type: "text", text: "first reply" }],
				provider: "anthropic",
				model: "claude-opus-4-7",
				timestamp: AT_MS,
			});
			// A second branch from the first message.
			manager.branch(first);
			manager.appendMessage({
				role: "user",
				content: [{ type: "text", text: "second branch" }],
				timestamp: AT_MS,
			});
			const tree = manager.getTree();
			return {
				labels: [],
				branches: [manager.getBranch().map((entry) => entry.type)],
				treeShape: tree.map((node) => ({ type: node.entry.type, children: node.children.length })),
			};
		}),
	);

	// A compaction through the store: the boundary records the system message and the tokens before.
	stores.push(
		storeCase("compaction", (manager) => {
			const first = manager.appendMessage({
				role: "system",
				content: "you are a coding agent",
				timestamp: AT_MS,
			});
			manager.appendMessage({
				role: "user",
				content: [{ type: "text", text: "question" }],
				timestamp: AT_MS,
			});
			manager.appendCompaction("a summary of the first turn", first, 500, { detail: true }, false);
			manager.appendMessage({
				role: "user",
				content: [{ type: "text", text: "next question" }],
				timestamp: AT_MS,
			});
			return { labels: [], branches: [] };
		}),
	);

	// A branch with a summary, which records the abandoned path's tip.
	stores.push(
		storeCase("branch-with-summary", (manager) => {
			const first = manager.appendMessage({
				role: "user",
				content: [{ type: "text", text: "first" }],
				timestamp: AT_MS,
			});
			manager.appendMessage({
				role: "assistant",
				content: [{ type: "text", text: "reply" }],
				provider: "anthropic",
				model: "claude-opus-4-7",
				timestamp: AT_MS,
			});
			manager.branchWithSummary(first, "the abandoned reply", { d: 1 }, true);
			return { labels: [], branches: [] };
		}),
	);

	// A context edit through the store, including the three refusals.
	stores.push(
		storeCase("context-edit", (manager) => {
			const first = manager.appendMessage({
				role: "user",
				content: [{ type: "text", text: "first" }],
				timestamp: AT_MS,
			});
			const refusals = [];
			// A target that does not exist.
			try {
				manager.appendContextEdit("nope", null);
			} catch (error) {
				refusals.push(error.message);
			}
			// A target that is not editable.
			const thinking = manager.appendThinkingLevelChange("high");
			try {
				manager.appendContextEdit(thinking, null);
			} catch (error) {
				refusals.push(error.message);
			}
			// A malformed replacement.
			try {
				manager.appendContextEdit(first, { notContent: 1 });
			} catch (error) {
				refusals.push(error.message);
			}
			manager.appendContextEdit(first, { content: "edited" });
			return { labels: [], branches: [], refusals };
		}),
	);

	rmSync(root, { recursive: true, force: true });

	return {
		generatedBy: "tools/suites/coding_agent_session_manager.mjs",
		source: "packages/coding-agent/src/core/session-manager.ts",
		at: AT,
		atMs: AT_MS,
		currentVersion: CURRENT_SESSION_VERSION,
		cases,
		edits,
		conversion,
		parser,
		ids,
		migration,
		stores,
	};
}
