// Golden values for Chord's foundation: contract fingerprints, hash64, error envelopes, params and address
// keys, canonical JSON, and the error table.
//
// Loads `packages/chord/src` directly (Node 26 strips types, and `--conditions=source` resolves
// `@earendil-works/pi-schema` to its TypeScript). Everything recorded here is the *expected* value the Rust
// port must reproduce; the inputs are recorded beside them so `tools/verify-oracles.sh` can corrupt an
// expected value and see the test fail.
//
// Usage: node --conditions=source tools/gen-golden.mjs chord_foundation

import {
	event,
	evolve,
	grantable,
	hostKind,
	int,
	keyed,
	local,
	method,
	obj,
	opt,
	oneOf,
	queries,
	remote,
	str,
	union,
	arr,
	bytes,
	nul,
} from "/home/malachi/pi/packages/chord/src/contracts/index.ts";
import { NORMAL_FORM_VERSION, hash64 } from "/home/malachi/pi/packages/chord/src/contracts/internal.ts";
import {
	CHORD_ERROR_REASONS,
	PROTOCOL_VERSION,
	chordErrorFromJson,
	invalid,
} from "/home/malachi/pi/packages/chord/src/data/internal.ts";
import { ChordError, forbidden } from "/home/malachi/pi/packages/chord/src/data/index.ts";
import { canonicalJson, canonicalJsonOnly, principalJson, principalKey } from "/home/malachi/pi/packages/chord/src/data/internal.ts";
import { joinKey } from "/home/malachi/pi/packages/chord/src/contracts/internal.ts";
import { checkParams, identityKey } from "/home/malachi/pi/packages/chord/src/data/internal.ts";
import { BACKGROUND_CONTEXT } from "/home/malachi/pi/packages/chord/src/context/index.ts";

const context = BACKGROUND_CONTEXT;
const Server = hostKind("server");
const Session = hostKind("session", { id: str() });

/** A contract's fingerprint and version, which is what a declaration produces. */
function declared(contract) {
	return { name: contract.name, kind: contract.kind, version: contract.version, fingerprint: contract.fingerprint };
}

const contracts = {
	// The original's own pinned case: a remote contract with a grantable method and a flag.
	notes: declared(
		remote("notes", {
			version: 1,
			params: { session: str() },
			hostAddress: () => Server(),
			state: { notes: obj({ text: str() }) },
			methods: { add: grantable(method(obj({ text: str() }), str())) },
			flags: { export: { namespace: "notes", key: "export", params: [] } },
		}),
	),
	// A contract with nothing but a name and params.
	bare: declared(remote("bare", { version: 1, params: {}, hostAddress: () => Server() })),
	// A local contract with every member kind.
	store: declared(
		local("store", {
			version: 3,
			params: { session: str() },
			members: {
				count: int(),
				note: keyed(str()),
				meta: keyed(obj({ at: str() }), Session),
				clear: method(),
				paddle: event(obj({ x: int(), y: int() })),
				sessions: queries(obj({ id: str() }), { visible: obj({ archived: opt(int()) }) }),
				note2: keyed(str()),
			},
		}),
	),
	// An evolve history: v1, then a changed state member and a removed method.
	evolved: (() => {
		const v1 = local("evolved", {
			version: 1,
			params: {},
			members: { s: str(), m: method(), gone: str() },
		});
		const v2 = evolve(v1, (e) => e.state("s", int()).removeMethod("m"));
		const v3 = evolve(v2, (e) => e.addState("t", arr(str())).addEvent("e", int()));
		return { v1: declared(v1), v2: declared(v2), v3: declared(v3) };
	})(),
	// Schemas the snapshot's vocabulary decides: what changes a fingerprint and what does not.
	schemas: (() => {
		const base = (state) =>
			remote("n", { version: 1, params: {}, hostAddress: () => Server(), state: { s: state } }).fingerprint;
		return {
			plain: base(str()),
			annotated: base({ type: "string", title: "T", description: "d", examples: ["x"] }),
			withDefault: base({ type: "string", default: "x" }),
			withBounds: base({ type: "string", maxLength: 3 }),
			withFormat: base({ type: "string", format: "email" }),
			unionOne: base(union([str(), int()])),
			unionOther: base(union([int(), str()])),
			closedObj: base(obj({})),
			openObj: base({ type: "object", properties: {} }),
			readOnly: base({ type: "string", readOnly: true }),
			withBytes: base(bytes({ max: 4 })),
			nullable: base(union([str(), nul()])),
			sortedRequired: base({
				type: "object",
				properties: { b: { type: "string" }, a: { type: "string" } },
				required: ["b", "a"],
			}),
			sortedRequiredOther: base({
				type: "object",
				properties: { a: { type: "string" }, b: { type: "string" } },
				required: ["a", "b"],
			}),
			oneOfLiterals: base(oneOf("read", "write")),
			oneOfOtherOrder: base(oneOf("write", "read")),
		};
	})(),
	// Params order is identity: two contracts that differ only in field order differ in fingerprint.
	paramOrder: {
		ab: declared(remote("n", { version: 1, params: { a: str(), b: int() }, hostAddress: () => Server() })),
		ba: declared(remote("n", { version: 1, params: { b: int(), a: str() }, hostAddress: () => Server() })),
	},
	// The name and the version are not part of the fingerprint.
	nameAndVersion: {
		a1: declared(remote("a", { version: 1, params: {}, hostAddress: () => Server() })),
		b7: declared(remote("b", { version: 7, params: {}, hostAddress: () => Server() })),
	},
};

/** `hash64` over a set of texts: the hash is the fingerprint's only non-schema input. */
const hashes = ["", "abc", "a|b", "{\"normalFormVersion\":2,\"value\":{}}", "héllo 🙂"].map((text) => ({
	text,
	hash: hash64(text),
}));

const normalFormVersion = NORMAL_FORM_VERSION;

/** Error envelopes: each message's JSON, and what rebuilding it from that JSON gives. */
const errors = [
	{ message: invalid("args", "args/x: expected string"), expectCode: "invalid", expectReason: "args" },
	{ message: invalid("cycle", "a cycle"), expectCode: "invalid", expectReason: "cycle" },
	{ message: forbidden("no access"), expectCode: "forbidden", expectReason: null },
	{
		// The revocation's own reason, with the message for the person in `details`.
		message: new ChordError({
			code: "forbidden",
			reason: "revoked",
			message: "revoked",
			details: { message: { namespace: "n", key: "k", params: [] } },
		}),
		expectCode: "forbidden",
		expectReason: "revoked",
	},
].map(({ message, expectCode, expectReason }) => ({
	json: message.toJSON(),
	code: message.code,
	reason: message.reason ?? null,
	rebuild: chordErrorFromJson(message.toJSON()).toJSON(),
	expectCode,
	expectReason,
}));

// Malformed envelopes: each must be refused by chordErrorFromJson.
const badEnvelopes = [
	{ code: "gone", reason: "args", message: "m" },
	{ code: "invalid", message: "m" },
	{ code: "nope", message: "m" },
	{ code: "gone", message: "m", stack: "s" },
	{ code: "gone", message: 1 },
	{ reason: "args", message: "m" },
].map((raw) => {
	try {
		chordErrorFromJson(raw);
		return { raw, refused: false };
	} catch {
		return { raw, refused: true };
	}
});

/** The error table and the protocol version. */
const errorTable = Object.entries(CHORD_ERROR_REASONS).map(([code, reasons]) => ({ code, reasons: [...reasons] }));
const protocolVersion = PROTOCOL_VERSION;

/**
 * Params: the key of a checked params object, and what an invalid one is refused with.
 *
 * The keys are what an object's identity contains, so they are compared exactly.
 */
const Notes = remote("notes", {
	version: 1,
	params: { session: str(), shard: int() },
	hostAddress: () => Server(),
});
const params = [
	{ input: { session: "S1", shard: 2 }, expectOk: true },
	{ input: { session: "S1" }, expectOk: false },
	{ input: { session: "S1", shard: 2, extra: 1 }, expectOk: false },
	{ input: { session: 1, shard: 2 }, expectOk: false },
	{ input: { session: "a|b", shard: 2 }, expectOk: true },
].map(({ input, expectOk }) => {
	try {
		const checked = checkParams(Notes, input, context);
		return {
			input,
			ok: true,
			key: checked.key,
			expectOk,
			...identityKeyOf(Notes, checked.key),
		};
	} catch (error) {
		return { input, ok: false, message: error.message, code: error.code, reason: error.reason, expectOk };
	}
});

/** `identityKey` for a checked params key, as an object's identity is built. */
function identityKeyOf(contract, key) {
	return { identity: identityKey(contract, key, "guest|S1"), localIdentity: identityKey(contract, key) };
}

/** Addresses: keys and the round trip from a key back to an address. */
const addresses = [
	{ kind: "session", input: { id: "S1" } },
	{ kind: "session", input: { id: "a|b" } },
	{ kind: "server", input: {} },
].map(({ kind, input }) => {
	const declared = kind === "session" ? Session : Server;
	const address = declared(input);
	return { kind, input, key: address.key, expectKind: kind };
});

/** Canonical JSON and the principal key: one text per value, whatever its key order. */
const canonical = [
	{ input: { b: 1, a: 2 }, },
	{ input: [1, "x", null, true] },
	{ input: { nested: { z: 1, a: [{ y: 1, b: 2 }] } } },
	{ input: -0 },
	{ input: "a\"b\\c\n\u0001" },
].map(({ input }) => ({ input, text: canonicalJson(input, context) }));

const principals = [
	{ input: { kind: "guest", session: "S1" } },
	{ input: { session: "S1", kind: "guest" } },
	{ input: { kind: "owner", access: "local" } },
].map(({ input }) => ({
	// The field order as pairs: a JSON object read back from the fixture would lose insertion order, and
	// the wire text depends on it.
	pairs: Object.entries(input),
	key: principalKey(input, context),
	wire: principalJson(input, context),
}));

/** Join keys: the escaping that keeps two part lists apart. */
const joinKeys = [
	["a", "b"],
	["a|b", "c"],
	["a", "b|c"],
	["a\\b", "c"],
	["notes", "S1", "guest|S1"],
].map((parts) => ({ parts, key: joinKey(parts) }));

/** What a bad params value is refused with: the message, the code and the reason. */
const refusals = params.filter((entry) => !entry.ok);

/** A canonical-JSON refusal: a value that is no JSON. */
let canonicalRefusal;
try {
	canonicalJsonOnly({ a: undefined }, context);
	canonicalRefusal = { refused: false };
} catch (error) {
	canonicalRefusal = { refused: true, message: error.message, code: error.code, reason: error.reason };
}

/** The recorded values, as `tools/gen-golden.mjs` expects them. */
export async function generate() {
	return {
		normalFormVersion,
		protocolVersion,
		errorTable,
		contracts,
		hashes,
		errors,
		badEnvelopes,
		params,
		refusals,
		addresses,
		canonical,
		principals,
		joinKeys,
		canonicalRefusal,
	};
}
