// Drive the real `documents` stack (definitions, slots, transactions, address sources) through
// scripted sequences and record what every step did.
//
// Run from `packages/chord` (its `node_modules` resolves `@earendil-works/pi-schema`):
//
//   node --conditions=source /home/malachi/rust-pi/tools/suites/chord_documents.mjs \
//     > /home/malachi/rust-pi/crates/chord/tests/fixtures/chord_documents.json
//
// `--conditions=source` is required: the schema package ships TypeScript only in this checkout.
//
// A script declares host kinds and document definitions, opens one `Documents` for them (label
// `oracle`, its own `Batch`, no store), watches the addresses it names and runs steps. Every step
// records the addresses' present/value/revision after it, the frames the watches got, the commit's
// counts and the error it threw. Nothing is hand-written: every recorded field is read off the real
// objects.
//
// The transaction callback is where a script writes: `draft.count = 1`, `draft.list.push("x")`,
// `delete draft.gone`. Each write is a step's `writes` entry, applied through the draft exactly as
// plugin code would.

import { BACKGROUND_CONTEXT as context } from "/home/malachi/pi/packages/chord/src/context/index.ts";
import { hostKind, str } from "/home/malachi/pi/packages/chord/src/contracts/index.ts";
import { defineState } from "/home/malachi/pi/packages/chord/src/documents/index.ts";
import { Documents } from "/home/malachi/pi/packages/chord/src/documents/internal.ts";
import { SealToken } from "/home/malachi/pi/packages/chord/src/documents/fence.ts";
import { Batch } from "/home/malachi/pi/packages/chord/src/state/internal.ts";

/** A JSON value as text: `JSON.stringify` writes JavaScript's property order, which is a document's. */
const asText = (value) => (value === undefined ? null : JSON.stringify(value));

const segment = (raw) => (typeof raw === "number" ? raw : String(raw));

/** The draft's container at `path`, so a write can be made through it. */
function containerAt(draft, path) {
	let current = draft;
	for (const raw of path.slice(0, -1)) current = current[segment(raw)];
	return current;
}

/** The array a `push` or `splice` targets. */
function arrayAt(draft, path) {
	return path.length === 0 ? draft : containerAt(draft, path)[segment(path[path.length - 1])];
}

/** Applies one write to the draft. */
function write(draft, step) {
	const path = step.path ?? [];
	if (path.length === 0 && step.op !== "push" && step.op !== "splice") {
		throw new Error(`${step.op} needs a path`);
	}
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
		case "push": {
			arrayAt(draft, path).push(...step.items);
			return;
		}
		case "splice": {
			arrayAt(draft, path).splice(step.start, step.delete, ...step.items);
			return;
		}
		default:
			throw new Error(`unknown write op ${step.op}`);
	}
}

/** Async flush: every watch's delivery is a microtask, and a macrotask drains all of them. */
const flush = () => new Promise((resolve) => setTimeout(resolve, 0));

/** A named migration both the fixture and the port implement: `{n: k}` becomes `{count: k}`. */
const MIGRATIONS = {
	n_to_count: (old) => ({ count: old.n ?? 0 }),
	rename_text: (old) => ({ text: old.label ?? "" }),
};

/** Builds a state definition from its fixture descriptor. */
function definitionOf(descriptor, kinds) {
	const keyed =
		descriptor.keyed === null || descriptor.keyed === undefined
			? false
			: descriptor.keyed === "keys"
				? true
				: kinds.get(descriptor.keyed);
	return defineState(descriptor.name, {
		version: descriptor.version,
		schema: descriptor.schema,
		initial: () => structuredClone(descriptor.initial),
		...(descriptor.migrate === undefined
			? {}
			: { migrate: (old, _from) => MIGRATIONS[descriptor.migrate](old) }),
		...(descriptor.keyed === null || descriptor.keyed === undefined ? {} : { keyed }),
	});
}

/** One error as the fixture records it: the Chord code and reason, and the message both sides word. */
function errorOf(error) {
	return {
		code: error?.code ?? null,
		reason: error?.reason ?? null,
		kind: error?.code === undefined ? "declaration" : "chord",
		message: String(error?.message ?? error),
	};
}

/** Runs one script and returns its records. */
async function run(script, allDefinitions, allKinds) {
	const kinds = new Map(
		(script.kinds ?? allKinds).map((kind) => [
			kind.name,
			hostKind(kind.name, Object.fromEntries(kind.fields.map((field) => [field.name, str()]))),
		]),
	);
	const definitions = new Map(
		(script.definitions ?? allDefinitions).map((descriptor) => [
			descriptor.id,
			definitionOf(descriptor, kinds),
		]),
	);
	const batch = new Batch((error) => console.log("batch error", error), undefined);
	const documents = new Documents({
		label: "oracle",
		batch,
		context,
		store: undefined,
		fail: (error) => console.log("fail", error.message),
		report: (error) => console.log("report", error.kind, error.error),
		telemetry: context.telemetry,
	});
	const token = new SealToken();
	// A keyed document's `at(key)` pins belong to the attempt; the oracle only drafts and reads.
	const declarer = { at() { throw new Error("the oracle declares no pins"); } };
	const handles = new Map();
	const frames = [];
	const watched = [];

	const watch = async (descriptor, key) => {
		const handle = handles.get(descriptor);
		if (handle === undefined) return;
		let watch;
		if (key === null || key === undefined) watch = await handle.watch(context);
		else watch = await handle.watch(key, context);
		if (watch === undefined) return;
		watch.start((call) => {
			frames.push({
				address: descriptor,
				key: key === null || key === undefined ? null : key,
				kind: call.kind,
				ops: call.kind === "value" ? asText(call.ops) : null,
				value: call.kind === "value" ? asText(call.value) : null,
				retired: call.kind === "value" ? call.retired : null,
			});
			return Promise.resolve();
		});
		watched.push({ descriptor, key, watch });
	};

	/** Declares and hydrates the definitions the script starts with. */
	for (const id of script.declared) {
		handles.set(id, documents.declare(definitions.get(id), token, declarer));
	}
	documents.hydrate(
		new Map(script.declared.map((id) => [definitions.get(id).name, definitions.get(id)])),
		[],
		context,
	);
	for (const entry of script.watches ?? []) await watch(entry.document, entry.key);

	const snapshot = async () => {
		const addresses = [];
		for (const entry of script.addresses) {
			const handle = handles.get(entry.document);
			const key = entry.key ?? null;
			const record = { document: entry.document, key, present: false, value: null, revision: null };
			try {
				const slot = handle.slot;
				const stored = key === null ? "" : slot.keyOf(key);
				const tracker = slot.current(stored);
				record.present = tracker !== undefined;
				record.revision = tracker?.revision ?? null;
				record.value = key === null ? asText(slot.value) : asText(await handle.get(key, context));
			} catch (error) {
				record.error = errorOf(error);
			}
			addresses.push(record);
		}
		return addresses;
	};

	const records = [];
	for (const step of script.steps) {
		const mark = frames.length;
		const record = { step: step.kind, result: null, addresses: [], frames: [], stats: null, error: null };
		try {
			switch (step.kind) {
				case "tx": {
					let held;
					await documents.tx(
						async (tx) => {
							held = tx;
							for (const change of step.changes) {
								const handle = handles.get(change.document);
								const draft =
									change.key === null || change.key === undefined
										? await tx.draft(handle)
										: await tx.draft(handle, change.key);
								for (const each of change.writes ?? []) write(draft, each);
							}
						},
						token,
						context,
					);
					const counts = held.committed();
					record.stats = { documents: counts.documents, ops: counts.ops };
					break;
				}
				case "retire": {
					let held;
					await documents.tx(
						async (tx) => {
							held = tx;
							const handle = handles.get(step.document);
							if (step.key === null || step.key === undefined) await tx.retire(handle);
							else await tx.retire(handle, step.key);
						},
						token,
						context,
					);
					const counts = held.committed();
					record.stats = { documents: counts.documents, ops: counts.ops };
					break;
				}
				case "retireAndDraft": {
					let held;
					await documents.tx(
						async (tx) => {
							held = tx;
							const handle = handles.get(step.document);
							if (step.key === null || step.key === undefined) await tx.retire(handle);
							else await tx.retire(handle, step.key);
							const draft =
								step.key === null || step.key === undefined
									? await tx.draft(handle)
									: await tx.draft(handle, step.key);
							for (const each of step.writes ?? []) write(draft, each);
						},
						token,
						context,
					);
					const counts = held.committed();
					record.stats = { documents: counts.documents, ops: counts.ops };
					break;
				}
				case "value": {
					const handle = handles.get(step.document);
					record.result = {
						value:
							step.key === null || step.key === undefined
								? asText(handle.value)
								: asText(await handle.get(step.key, context)),
					};
					break;
				}
				case "keys": {
					const handle = handles.get(step.document);
					const keys = [];
					for await (const key of handle.keys(context)) keys.push(key);
					record.result = { keys };
					break;
				}
				case "keyOf": {
					const handle = handles.get(step.document);
					record.result = { key: handle.slot.keyOf(step.key) };
					break;
				}
				case "declare": {
					handles.set(step.definition, documents.declare(definitions.get(step.definition), token, declarer));
					record.result = { declared: true };
					break;
				}
				case "hydrate": {
					documents.hydrate(
						new Map(step.definitions.map((id) => [definitions.get(id).name, definitions.get(id)])),
						[],
						context,
					);
					record.result = { hydrated: true };
					break;
				}
				case "watch": {
					await watch(step.document, step.key ?? null);
					record.result = { watching: true };
					break;
				}
				case "fence": {
					documents.fence(token);
					record.result = { sealed: token.sealed };
					break;
				}
				case "end": {
					documents.end();
					record.result = { ended: true };
					break;
				}
				default:
					throw new Error(`unknown step kind ${step.kind}`);
			}
		} catch (error) {
			record.error = errorOf(error);
		}
		// Every watch delivers on its own microtask; one macrotask drains them all.
		await flush();
		record.frames = frames.slice(mark);
		record.addresses = await snapshot();
		records.push(record);
	}
	return records;
}

/** A definition descriptor as the fixture carries it: values whose order matters as text. */
function encodeDefinition(descriptor) {
	const encoded = { ...descriptor };
	if (descriptor.initial !== undefined) encoded.initial = asText(descriptor.initial);
	return encoded;
}

/** A step as the fixture carries it. */
function encodeStep(step) {
	const encoded = { ...step };
	if (step.changes !== undefined) {
		encoded.changes = step.changes.map((change) => ({
			...change,
			writes: (change.writes ?? []).map(encodeWrite),
		}));
	}
	if (step.writes !== undefined) encoded.writes = step.writes.map(encodeWrite);
	return encoded;
}

function encodeWrite(write) {
	const encoded = { ...write };
	if (write.value !== undefined) encoded.value = asText(write.value);
	if (write.items !== undefined) encoded.items = write.items.map(asText);
	return encoded;
}

const kinds = [{ name: "session", fields: [{ name: "id" }] }];

const definitions = [
	{
		id: "counter",
		name: "counter",
		version: 1,
		schema: {
			type: "object",
			properties: {
				count: { type: "number" },
				label: { type: "string" },
				meta: { type: "object", properties: { seen: { type: "number" } }, required: ["seen"], additionalProperties: false },
				list: { type: "array", items: { type: "string" } },
			},
			required: ["count"],
			additionalProperties: false,
		},
		initial: { count: 0, meta: { seen: 0 }, list: ["a", "b", "c"] },
	},
	{
		id: "profile",
		name: "profile",
		version: 1,
		schema: {
			type: "object",
			properties: {
				name: { type: "string" },
				tags: { type: "array", items: { type: "string" } },
			},
			required: ["name"],
			additionalProperties: false,
		},
		initial: { name: "", tags: [] },
	},
	{
		id: "notes",
		name: "notes",
		version: 1,
		schema: {
			type: "object",
			properties: { text: { type: "string" }, pinned: { type: "boolean" } },
			required: ["text"],
			additionalProperties: false,
		},
		initial: { text: "", pinned: false },
		keyed: "keys",
	},
	{
		id: "sessions",
		name: "sessions",
		version: 1,
		schema: {
			type: "object",
			properties: { n: { type: "number" } },
			required: ["n"],
			additionalProperties: false,
		},
		initial: { n: 0 },
		keyed: "session",
	},
	{
		id: "counter2",
		name: "counter",
		version: 2,
		schema: {
			type: "object",
			properties: { count: { type: "number" } },
			required: ["count"],
			additionalProperties: false,
		},
		initial: { count: 0 },
		migrate: "n_to_count",
	},
	{
		id: "notes2",
		name: "notes",
		version: 2,
		schema: {
			type: "object",
			properties: { text: { type: "string" }, pinned: { type: "boolean" } },
			required: ["text"],
			additionalProperties: false,
		},
		initial: { text: "", pinned: true },
		keyed: "keys",
		migrate: "rename_text",
	},
	{
		id: "counterKeyed",
		name: "counter",
		version: 1,
		schema: { type: "object", properties: { count: { type: "number" } }, required: ["count"], additionalProperties: false },
		initial: { count: 0 },
		keyed: "keys",
	},
	{
		id: "counterOlder",
		name: "counter",
		version: 0,
		schema: { type: "object", properties: { count: { type: "number" } }, required: ["count"], additionalProperties: false },
		initial: { count: 0 },
	},
	{
		id: "counterOtherSchema",
		name: "counter",
		version: 1,
		schema: { type: "object", properties: { other: { type: "number" } }, required: ["other"], additionalProperties: false },
		initial: { other: 0 },
	},
];

const scripts = [
	{
		name: "createReadAndWrite",
		declared: ["counter"],
		addresses: [{ document: "counter", key: null }],
		watches: [{ document: "counter", key: null }],
		steps: [
			{ kind: "value", document: "counter", key: null },
			{
				kind: "tx",
				changes: [{ document: "counter", key: null, writes: [{ op: "set", path: ["count"], value: 1 }] }],
			},
			{ kind: "value", document: "counter", key: null },
			{
				kind: "tx",
				changes: [{ document: "counter", key: null, writes: [{ op: "set", path: ["count"], value: 2 }] }],
			},
		],
	},
	{
		name: "severalWritesOneCommit",
		declared: ["counter"],
		addresses: [{ document: "counter", key: null }],
		watches: [{ document: "counter", key: null }],
		steps: [
			{
				kind: "tx",
				changes: [
					{
						document: "counter",
						key: null,
						writes: [
							{ op: "set", path: ["count"], value: 5 },
							{ op: "set", path: ["label"], value: "five" },
							{ op: "set", path: ["meta", "seen"], value: 3 },
							{ op: "push", path: ["list"], items: ["d"] },
							{ op: "set", path: ["count"], value: 6 },
						],
					},
				],
			},
			{ kind: "value", document: "counter", key: null },
		],
	},
	{
		name: "nestedObjectWrite",
		declared: ["counter"],
		addresses: [{ document: "counter", key: null }],
		watches: [{ document: "counter", key: null }],
		steps: [
			{
				kind: "tx",
				changes: [{ document: "counter", key: null, writes: [{ op: "set", path: ["meta", "seen"], value: 7 }] }],
			},
			{
				kind: "tx",
				changes: [
					{ document: "counter", key: null, writes: [{ op: "set", path: ["meta"], value: { seen: 9, extra: true } }] },
				],
			},
		],
	},
	{
		name: "arraySplice",
		declared: ["counter"],
		addresses: [{ document: "counter", key: null }],
		watches: [{ document: "counter", key: null }],
		steps: [
			{
				kind: "tx",
				changes: [
					{ document: "counter", key: null, writes: [{ op: "splice", path: ["list"], start: 1, delete: 1, items: ["x"] }] },
				],
			},
			{
				kind: "tx",
				changes: [{ document: "counter", key: null, writes: [{ op: "push", path: ["list"], items: ["y", "z"] }] }],
			},
			{
				kind: "tx",
				changes: [
					{ document: "counter", key: null, writes: [{ op: "splice", path: ["list"], start: 0, delete: 2, items: [] }] },
				],
			},
		],
	},
	{
		name: "twoDocumentsOneTransaction",
		declared: ["counter", "profile"],
		addresses: [
			{ document: "counter", key: null },
			{ document: "profile", key: null },
		],
		watches: [
			{ document: "counter", key: null },
			{ document: "profile", key: null },
		],
		steps: [
			{
				kind: "tx",
				changes: [
					{ document: "counter", key: null, writes: [{ op: "set", path: ["count"], value: 2 }] },
					{ document: "profile", key: null, writes: [{ op: "set", path: ["name"], value: "ada" }] },
				],
			},
			{ kind: "value", document: "counter", key: null },
			{ kind: "value", document: "profile", key: null },
		],
	},
	{
		name: "noopTransaction",
		declared: ["counter"],
		addresses: [{ document: "counter", key: null }],
		watches: [{ document: "counter", key: null }],
		steps: [
			// A transaction with no writes at all.
			{ kind: "tx", changes: [] },
			// A write back to the base value emits no ops, so nothing is adopted.
			{
				kind: "tx",
				changes: [{ document: "counter", key: null, writes: [{ op: "set", path: ["count"], value: 0 }] }],
			},
			{ kind: "value", document: "counter", key: null },
		],
	},
	{
		name: "retireAndRecreate",
		declared: ["counter"],
		addresses: [{ document: "counter", key: null }],
		watches: [{ document: "counter", key: null }],
		steps: [
			{
				kind: "tx",
				changes: [{ document: "counter", key: null, writes: [{ op: "set", path: ["count"], value: 4 }] }],
			},
			{ kind: "retire", document: "counter", key: null },
			{ kind: "value", document: "counter", key: null },
			// A retirement of an absent document is a no-op.
			{ kind: "retire", document: "counter", key: null },
			// Drafted again after the retirement: one root replacement, flagged.
			{
				kind: "tx",
				changes: [{ document: "counter", key: null, writes: [{ op: "set", path: ["count"], value: 8 }] }],
			},
		],
	},
	{
		name: "retireThenDraftInOneTransaction",
		declared: ["counter"],
		addresses: [{ document: "counter", key: null }],
		watches: [{ document: "counter", key: null }],
		steps: [
			{
				kind: "tx",
				changes: [{ document: "counter", key: null, writes: [{ op: "set", path: ["count"], value: 3 }] }],
			},
			{
				kind: "tx",
				changes: [{ document: "counter", key: null, writes: [{ op: "set", path: ["count"], value: 9 }] }],
			},
			// The retirement, then a draft from `initial()` in the same transaction: one flagged root
			// replacement, not a delta over the retired value.
			{
				kind: "retireAndDraft",
				document: "counter",
				key: null,
				writes: [{ op: "set", path: ["count"], value: 11 }],
			},
		],
	},
	{
		name: "keyedDocuments",
		declared: ["notes"],
		addresses: [
			{ document: "notes", key: "a" },
			{ document: "notes", key: "b" },
			{ document: "notes", key: "missing" },
		],
		watches: [],
		steps: [
			{
				kind: "tx",
				changes: [
					{ document: "notes", key: "a", writes: [{ op: "set", path: ["text"], value: "first" }] },
					{ document: "notes", key: "b", writes: [{ op: "set", path: ["text"], value: "second" }] },
				],
			},
			{ kind: "keys", document: "notes" },
			{ kind: "value", document: "notes", key: "a" },
			{ kind: "value", document: "notes", key: "missing" },
			// Write one key twice in one transaction: the same draft.
			{
				kind: "tx",
				changes: [
					{ document: "notes", key: "a", writes: [{ op: "set", path: ["text"], value: "one" }] },
					{ document: "notes", key: "a", writes: [{ op: "set", path: ["pinned"], value: true }] },
				],
			},
			{ kind: "watch", document: "notes", key: "a" },
			{
				kind: "tx",
				changes: [{ document: "notes", key: "a", writes: [{ op: "set", path: ["text"], value: "watched" }] }],
			},
			{ kind: "retire", document: "notes", key: "b" },
			{ kind: "keys", document: "notes" },
			{ kind: "value", document: "notes", key: "b" },
		],
	},
	{
		name: "addressKeys",
		kinds,
		declared: ["sessions", "notes"],
		addresses: [
			{ document: "sessions", key: { kind: "session", params: { id: "S1" } } },
			{ document: "notes", key: "a" },
		],
		watches: [],
		steps: [
			// The address/key round trip: the handle's key of an address, and the address a stored key
			// decodes to.
			{ kind: "keyOf", document: "sessions", key: { kind: "session", params: { id: "S1" } } },
			{
				kind: "tx",
				changes: [{ document: "sessions", key: { kind: "session", params: { id: "S1" } }, writes: [{ op: "set", path: ["n"], value: 3 }] }],
			},
			{ kind: "keys", document: "sessions" },
			{ kind: "value", document: "sessions", key: { kind: "session", params: { id: "S1" } } },
			// A string where an address is expected, and a key holding NUL.
			{ kind: "keyOf", document: "sessions", key: "S1" },
			{ kind: "keyOf", document: "notes", key: "a\0b" },
			// A write through a key holding NUL is refused before anything is drafted.
			{
				kind: "tx",
				changes: [{ document: "notes", key: "a\0b", writes: [{ op: "set", path: ["text"], value: "x" }] }],
			},
		],
	},
	{
		name: "definitionChecks",
		declared: ["counter"],
		addresses: [],
		watches: [],
		steps: [
			// The same name declared with another schema at the same version.
			{ kind: "declare", definition: "counterOtherSchema" },
			// The same name declared older.
			{ kind: "declare", definition: "counterOlder" },
			// The same name declared keyed.
			{ kind: "declare", definition: "counterKeyed" },
			// The same name declared newer: accepted, and its handle is refused until it is hydrated.
			{ kind: "declare", definition: "counter2" },
		],
	},
	{
		name: "hydrateMigrates",
		declared: ["counter", "profile"],
		addresses: [
			{ document: "counter", key: null },
			{ document: "profile", key: null },
		],
		watches: [
			{ document: "counter", key: null },
			{ document: "profile", key: null },
		],
		steps: [
			{
				kind: "tx",
				changes: [
					{ document: "counter", key: null, writes: [{ op: "set", path: ["count"], value: 12 }] },
					{ document: "profile", key: null, writes: [{ op: "set", path: ["name"], value: "grace" }] },
				],
			},
			// `profile` is not declared by the new attempt: it is dropped, its watches end.
			{ kind: "hydrate", definitions: ["counter2"] },
			{ kind: "value", document: "counter", key: null },
		],
	},
	{
		name: "sealAndEnd",
		declared: ["counter"],
		addresses: [{ document: "counter", key: null }],
		watches: [],
		steps: [
			{ kind: "fence" },
			{
				kind: "tx",
				changes: [{ document: "counter", key: null, writes: [{ op: "set", path: ["count"], value: 1 }] }],
			},
			{ kind: "end" },
			{ kind: "value", document: "counter", key: null },
		],
	},
];

const output = {
	kinds,
	definitions: definitions.map(encodeDefinition),
	scripts: [],
};

for (const script of scripts) {
	output.scripts.push({
		name: script.name,
		declared: script.declared,
		addresses: script.addresses,
		watches: script.watches,
		steps: script.steps.map(encodeStep),
		records: await run(script, definitions, kinds),
	});
}

/** The recorded scripts, as `tools/gen-golden.mjs` expects them. */
export async function generate() {
	return output;
}
