// Drive the real `delta/tracker.ts` through short scripted sequences and record what each commit did.
//
// Run from `packages/chord` (its `node_modules` resolves `@earendil-works/pi-schema`):
//
//   node --conditions=source /home/malachi/rust-pi/tools/suites/chord_tracker.mjs \
//     > /home/malachi/rust-pi/crates/chord/tests/fixtures/chord_tracker.json
//
// `--conditions=source` is required: the schema package ships TypeScript only in this checkout.
//
// A script is an optional initial value plus steps. A step either opens a change and writes through the
// draft (`commit`, `hold`, `abort`), prepares a whole-value replacement (`replace`), adopts a prepared
// change (`adoptHeld`), or reads the tracked value (`value`). Each step records, verbatim, the ops the
// tracker emitted, the value its preparation produced, the revision after adopting, and whether it threw.
//
// Nothing here is hand-written as an expectation: every recorded field is read back off the real tracker.

import { appendText, track } from "/home/malachi/pi/packages/chord/src/delta/tracker.ts";

const segment = (raw) => (typeof raw === "number" ? raw : String(raw));

/**
 * A JSON value as text, which is how the fixture carries every value: `JSON.stringify` writes
 * JavaScript's property order, and a fixture read through a map that sorts keys would lose it.
 */
const asText = (value) => JSON.stringify(value);


/** The draft's container at `path`, so a write can be made through it. */
function containerAt(draft, path) {
	let current = draft;
	for (const raw of path.slice(0, -1)) current = current[segment(raw)];
	return current;
}

/** Applies one write to the draft. */
function write(draft, step) {
	const path = step.path ?? [];
	switch (step.op) {
		case "set": {
			const parent = containerAt(draft, path);
			parent[segment(path[path.length - 1])] = step.value;
			return;
		}
		case "delete": {
			const parent = containerAt(draft, path);
			delete parent[segment(path[path.length - 1])];
			return;
		}
		case "appendText": {
			const parent = containerAt(draft, path);
			appendText(parent, segment(path[path.length - 1]), step.text);
			return;
		}
		case "push": {
			const target = path.length === 0 ? draft : containerAt(draft, path)[segment(path[path.length - 1])];
			target.push(...step.items);
			return;
		}
		case "splice": {
			const target = path.length === 0 ? draft : containerAt(draft, path)[segment(path[path.length - 1])];
			target.splice(step.start, step.delete, ...step.items);
			return;
		}
		default:
			throw new Error(`unknown write op ${step.op}`);
	}
}

/** A short label for an error, so the fixture does not pin a message the port words differently. */
function classify(error) {
	const message = String(error?.message ?? error);
	if (message.includes("settled overlay")) return "settled";
	if (message.includes("read-only")) return "readOnly";
	if (message.includes("already been used")) return "alreadyUsed";
	if (message.includes("has been aborted")) return "aborted";
	if (message.includes("is stale")) return "stale";
	if (message.includes("different tracker")) return "wrongOwner";
	if (message.includes("not ready")) return "notReady";
	if (message.includes("needs a string")) return "notText";
	if (message.includes("needs a draft")) return "notDraft";
	return "write";
}

function run(script) {
	const tracker = track(script.initial);
	const records = [];
	let held;

	for (const step of script.steps) {
		const record = { step: step.kind, ops: null, value: null, revision: tracker.revision, error: null };
		try {
			switch (step.kind) {
				case "commit": {
					const change = tracker.beginChange();
					for (const writeStep of step.writes ?? []) write(change.state, writeStep);
					const prepared = change.prepare();
					record.ops = asText(prepared.ops);
					record.value = asText(prepared.value);
					record.baseRevision = prepared.baseRevision;
					if (step.adopt !== false) tracker.adopt(prepared);
					record.revision = tracker.revision;
					break;
				}
				case "hold": {
					const change = tracker.beginChange();
					for (const writeStep of step.writes ?? []) write(change.state, writeStep);
					held = change.prepare();
					record.ops = asText(held.ops);
					record.value = asText(held.value);
					break;
				}
				case "adoptHeld": {
					tracker.adopt(held);
					record.revision = tracker.revision;
					break;
				}
				case "abort": {
					const change = tracker.beginChange();
					for (const writeStep of step.writes ?? []) write(change.state, writeStep);
					change.abort();
					break;
				}
				case "abortHeld": {
					held.abort();
					break;
				}
				case "replace": {
					const prepared = tracker.prepareReplace(step.value);
					record.ops = asText(prepared.ops);
					record.value = asText(prepared.value);
					if (step.adopt !== false) tracker.adopt(prepared);
					record.revision = tracker.revision;
					break;
				}
				case "value": {
					record.value = asText(tracker.value);
					break;
				}
				case "writeAfterSettle": {
					// Writes through the draft of a change that was already prepared must throw.
					const change = tracker.beginChange();
					for (const writeStep of step.writes ?? []) write(change.state, writeStep);
					change.prepare();
					write(change.state, step.then);
					break;
				}
				default:
					throw new Error(`unknown step kind ${step.kind}`);
			}
		} catch (error) {
			record.error = classify(error);
			record.revision = tracker.revision;
		}
		records.push(record);
	}
	records.push({ step: "final", ops: null, value: asText(tracker.value), revision: tracker.revision, error: null });
	return records;
}

const scripts = [
	{
		name: "nestedObjectSet",
		initial: { id: 1, meta: { seen: 1, tags: { hot: false } }, title: "one" },
		steps: [
			{ kind: "commit", writes: [{ op: "set", path: ["title"], value: "two" }] },
			{ kind: "commit", writes: [{ op: "set", path: ["meta", "seen"], value: 2 }] },
			{
				kind: "commit",
				writes: [
					{ op: "set", path: ["meta", "tags", "hot"], value: true },
					{ op: "set", path: ["meta", "extra"], value: { deep: [1, 2] } },
				],
			},
			{ kind: "commit", writes: [{ op: "set", path: ["meta", "extra", "deep", 1], value: 3 }] },
		],
	},
	{
		name: "samePathTwice",
		initial: { a: 1, list: [1, 2, 3] },
		steps: [
			{
				kind: "commit",
				writes: [
					{ op: "set", path: ["a"], value: 5 },
					{ op: "set", path: ["a"], value: 7 },
					{ op: "set", path: ["list", 0], value: 9 },
					{ op: "set", path: ["list", 0], value: 10 },
				],
			},
			{ kind: "commit", writes: [{ op: "set", path: ["a"], value: 7 }] },
			{ kind: "commit", writes: [{ op: "delete", path: ["a"] }] },
			{ kind: "commit", writes: [{ op: "delete", path: ["absent"] }] },
		],
	},
	{
		name: "arrayInsertRemoveSplice",
		initial: { list: ["a", "b", "c", "d"], box: { list: [1, 2] } },
		steps: [
			{ kind: "commit", writes: [{ op: "push", path: ["list"], items: ["e", "f"] }] },
			{ kind: "commit", writes: [{ op: "splice", path: ["list"], start: 1, delete: 2, items: ["x"] }] },
			{ kind: "commit", writes: [{ op: "splice", path: ["list"], start: 0, delete: 0, items: ["start"] }] },
			{ kind: "commit", writes: [{ op: "set", path: ["list"], value: ["a", "b"] }] },
			{ kind: "commit", writes: [{ op: "push", path: ["box", "list"], items: [3] }] },
			{ kind: "commit", writes: [{ op: "splice", path: ["box", "list"], start: 0, delete: 1, items: [9] }] },
			{ kind: "commit", writes: [{ op: "set", path: ["list", 0], value: "z" }] },
			{ kind: "commit", writes: [{ op: "splice", path: ["list"], start: 1, delete: 1, items: [] }] },
		],
	},
	{
		name: "textAppendAndTrim",
		initial: { text: "hello", emoji: "x\u{1F600}", log: "" },
		steps: [
			{ kind: "commit", writes: [{ op: "appendText", path: ["text"], text: " world" }] },
			{ kind: "commit", writes: [{ op: "appendText", path: ["text"], text: "!" }] },
			{ kind: "commit", writes: [{ op: "appendText", path: ["emoji"], text: "y" }] },
			{ kind: "commit", writes: [{ op: "appendText", path: ["log"], text: "a\u{1F600}" }] },
			{ kind: "commit", writes: [{ op: "appendText", path: ["log"], text: "\u{1F600}b" }] },
			// A set that removes a prefix: the tail is shared, so the op is a trim and an append.
			{ kind: "commit", writes: [{ op: "set", path: ["text"], value: "lo world!" }] },
			// A set that only appends: one append op, no string comparison of the base.
			{ kind: "commit", writes: [{ op: "set", path: ["text"], value: "lo world!?" }] },
			// A set of a string sharing a prefix with an astral character in it.
			{ kind: "commit", writes: [{ op: "set", path: ["emoji"], value: "x\u{1F600}y" }] },
			{ kind: "commit", writes: [{ op: "appendText", path: ["emoji"], text: "\u{1F600}" }] },
		],
	},
	{
		name: "astralTrim",
		initial: { s: "a\u{1F600}b", p: "\u{1F600}a", q: "x\u{1F600}" },
		steps: [
			// The trim count is in code units even when the shared tail begins with a surrogate pair.
			{ kind: "commit", writes: [{ op: "set", path: ["s"], value: "\u{1F600}bc" }] },
			// A set that keeps nothing of the front is a set, not a trim.
			{ kind: "commit", writes: [{ op: "set", path: ["s"], value: "b" }] },
			{ kind: "commit", writes: [{ op: "set", path: ["q"], value: "\u{1F600}\u{1F600}" }] },
			{ kind: "commit", writes: [{ op: "appendText", path: ["p"], text: "b" }] },
			// Appending to a string whose last character is a pair.
			{ kind: "commit", writes: [{ op: "set", path: ["p"], value: "\u{1F600}abc" }] },
		],
	},
	{
		name: "draftPrepareAdopt",
		initial: { a: 1, nested: { b: 2 } },
		steps: [
			{ kind: "hold", writes: [{ op: "set", path: ["a"], value: 2 }] },
			{ kind: "value" },
			{ kind: "adoptHeld" },
			{ kind: "value" },
			{ kind: "hold", writes: [{ op: "set", path: ["nested", "c"], value: 3 }] },
			{ kind: "abortHeld" },
			{ kind: "adoptHeld" },
			{ kind: "value" },
		],
	},
	{
		name: "staleAndCompeting",
		initial: { a: 1 },
		steps: [
			{ kind: "hold", writes: [{ op: "set", path: ["a"], value: 2 }] },
			{ kind: "commit", writes: [{ op: "set", path: ["b"], value: 1 }] },
			{ kind: "adoptHeld" },
			{ kind: "value" },
			{ kind: "abort" },
			{ kind: "value" },
		],
	},
	{
		name: "textInterleavedWithSets",
		initial: { t: "x", u: "y", n: 1 },
		steps: [
			// Two appends to one key join into one op.
			{ kind: "commit", writes: [{ op: "appendText", path: ["t"], text: "a" }, { op: "appendText", path: ["t"], text: "b" }] },
			// An append after a set in the same change is part of the set's value, not an append op.
			{ kind: "commit", writes: [{ op: "set", path: ["u"], value: "y" }, { op: "appendText", path: ["u"], text: "z" }] },
			// A set after an append drops the append log: one set op.
			{ kind: "commit", writes: [{ op: "appendText", path: ["t"], text: "!" }, { op: "set", path: ["t"], value: "w" }] },
			// An append then a delete leaves only the delete.
			{ kind: "commit", writes: [{ op: "appendText", path: ["u"], text: "?" }, { op: "delete", path: ["u"] }] },
			// append_text needs a string at its key.
			{ kind: "commit", writes: [{ op: "appendText", path: ["n"], text: "x" }] },		],
	},
	{
		name: "rootArrayAndTwoContainers",
		initial: [1, 2, 3],
		steps: [
			{ kind: "commit", writes: [{ op: "push", path: [], items: [4] }] },
			{ kind: "commit", writes: [{ op: "splice", path: [], start: 0, delete: 1, items: [] }] },
			{ kind: "commit", writes: [{ op: "set", path: [0], value: 9 }] },
			{ kind: "replace", value: { a: [1], b: [2] } },
			{ kind: "commit", writes: [{ op: "push", path: ["a"], items: [9] }, { op: "push", path: ["b"], items: [8] }] },
			// A shallow write and a deep one in one change: the shallower path emits first.
			{ kind: "commit", writes: [{ op: "push", path: ["a"], items: [7] }, { op: "set", path: ["c"], value: 1 }] },
		],
	},
	{
		name: "nestedContainerOrder",
		initial: { a: { b: [1] }, rows: [{ n: 1, m: 2 }] },
		steps: [
			// A write on the parent object and one on its child array: the parent's path is shallower, so
			// its op comes first even though the array's push was written first.
			{ kind: "commit", writes: [{ op: "push", path: ["a", "b"], items: [2] }, { op: "set", path: ["a", "c"], value: 5 }] },
			// Two keys of one object: the order they were written in.
			{ kind: "commit", writes: [{ op: "set", path: ["a", "y"], value: 1 }, { op: "set", path: ["a", "x"], value: 2 }] },
			// An element write and a sibling-element write in one change.
			{ kind: "commit", writes: [{ op: "set", path: ["rows", 0, "n"], value: 10 }, { op: "set", path: ["rows", 0, "m"], value: 20 }] },
		],
	},
	{
		name: "replace",
		initial: { a: 1 },
		steps: [
			{ kind: "replace", value: { a: 1 } },
			{ kind: "replace", value: { a: 2, list: [1, 2] } },
			{ kind: "value" },
			{ kind: "commit", writes: [{ op: "push", path: ["list"], items: [3] }] },
			{ kind: "replace", value: [1, 2, 3], adopt: false },
		],
	},
	{
		name: "writeAfterSettle",
		initial: { a: 1 },
		steps: [
			{
				kind: "writeAfterSettle",
				writes: [{ op: "set", path: ["a"], value: 2 }],
				then: { op: "set", path: ["a"], value: 3 },
			},
			{ kind: "value" },
		],
	},
	{
		name: "elementWritesAcrossSplices",
		initial: { rows: [{ n: 1 }, { n: 2 }, { n: 3 }] },
		steps: [
			// Write, then splice the element before it: its logical index follows it.
			{ kind: "commit", writes: [{ op: "set", path: ["rows", 1, "n"], value: 9 }, { op: "splice", path: ["rows"], start: 0, delete: 1, items: [] }] },
			// Splice first, then write through the element now at the front.
			{ kind: "commit", writes: [{ op: "splice", path: ["rows"], start: 0, delete: 1, items: [] }, { op: "set", path: ["rows", 0, "n"], value: 10 }] },
			// Insert before a written element: the write's index moves with it.
			{ kind: "commit", writes: [{ op: "set", path: ["rows", 0, "n"], value: 11 }, { op: "splice", path: ["rows"], start: 0, delete: 0, items: [{ n: 0 }] }] },
			// Replacing an element after writing inside it: the replacement wins, one set op.
			{ kind: "commit", writes: [{ op: "set", path: ["rows", 0, "n"], value: 13 }, { op: "set", path: ["rows", 0], value: { n: 7 } }] },
			// Two pushed elements written through in one change: the insert carries both writes.
			{ kind: "commit", writes: [{ op: "push", path: ["rows"], items: [{ n: 1 }, { n: 2 }] }, { op: "set", path: ["rows", 1, "n"], value: 21 }, { op: "set", path: ["rows", 2, "n"], value: 22 }] },
			// A new key on an element a splice kept: the splice op plus the set.
			{ kind: "commit", writes: [{ op: "splice", path: ["rows"], start: 0, delete: 1, items: [] }, { op: "set", path: ["rows", 0, "z"], value: 1 }] },
			// An element spliced away takes its pending write with it.
			{ kind: "commit", writes: [{ op: "set", path: ["rows", 0, "n"], value: 12 }, { op: "splice", path: ["rows"], start: 0, delete: 1, items: [] }] },
		],
	},
	{
		name: "netNoopAndReadded",
		initial: { a: 1, b: 2, gone: 3, box: {} },
		steps: [
			// A write back to the base value emits nothing.
			{ kind: "commit", writes: [{ op: "set", path: ["a"], value: 2 }, { op: "set", path: ["a"], value: 1 }] },
			// A key added and then deleted leaves no op.
			{ kind: "commit", writes: [{ op: "set", path: ["new"], value: 1 }, { op: "delete", path: ["new"] }] },
			// A key deleted and written again is a delete and a set, so the key's order follows the draft.
			{ kind: "commit", writes: [{ op: "delete", path: ["gone"] }, { op: "set", path: ["gone"], value: 7 }] },
			// Two keys in one change emit in the order they were written.
			{ kind: "commit", writes: [{ op: "set", path: ["b"], value: 20 }, { op: "set", path: ["a"], value: 10 }] },
			// A write below one container and a write to another key: the shallower path comes first.
			{ kind: "commit", writes: [{ op: "set", path: ["box", "x"], value: 1 }, { op: "set", path: ["b"], value: 21 }] },
		],
	},
	{
		name: "arrayOfObjects",
		initial: { rows: [{ id: 1, n: 1 }, { id: 2, n: 2 }], empty: [] },
		steps: [
			{ kind: "commit", writes: [{ op: "set", path: ["rows", 0, "n"], value: 10 }] },
			{ kind: "commit", writes: [{ op: "push", path: ["rows"], items: [{ id: 3, n: 3 }] }] },
			{ kind: "commit", writes: [{ op: "set", path: ["rows", 2, "n"], value: 30 }] },
			{ kind: "commit", writes: [{ op: "push", path: ["empty"], items: [1] }] },
			{ kind: "commit", writes: [{ op: "splice", path: ["empty"], start: 2, delete: 0, items: [7] }] },
			{ kind: "commit", writes: [{ op: "splice", path: ["rows"], start: 0, delete: 1, items: [] }] },
			// A write inside an element, in a change that also appends to the array.
			{ kind: "commit", writes: [{ op: "set", path: ["rows", 0, "n"], value: 20 }, { op: "push", path: ["rows"], items: [{ id: 4, n: 4 }] }] },
			// A write to an element that a later splice moves: the element's logical index follows it.
			{ kind: "commit", writes: [{ op: "set", path: ["rows", 1, "n"], value: 9 }, { op: "splice", path: ["rows"], start: 0, delete: 1, items: [] }] },
			// A written element that the same change splices away leaves only the splice.
			{ kind: "commit", writes: [{ op: "set", path: ["rows", 0, "n"], value: 99 }, { op: "splice", path: ["rows"], start: 0, delete: 1, items: [] }] },
		],
	},
];

/**
 * A step as the fixture carries it: every value and every item as text, so a JSON reader that sorts
 * object keys cannot change the property order the tracker's ops and values depend on.
 */
function encodeStep(step) {
	const encoded = { ...step };
	if (step.value !== undefined) encoded.value = asText(step.value);
	if (step.items !== undefined) encoded.items = step.items.map(asText);
	if (step.writes !== undefined) encoded.writes = step.writes.map(encodeStep);
	if (step.then !== undefined) encoded.then = encodeStep(step.then);
	return encoded;
}

const output = {
	scripts: scripts.map((script) => ({
		name: script.name,
		initial: asText(script.initial),
		steps: script.steps.map(encodeStep),
		records: run(script),
	})),
};
/** The recorded scripts, as `tools/gen-golden.mjs` expects them. */
export async function generate() {
	return output;
}
