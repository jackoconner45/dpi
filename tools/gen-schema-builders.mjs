// Writes the builder oracle: the exact JSON each builder emits for a fixed set of calls.
//
// The builders' value is the schema text they emit - the `required` list, `additionalProperties: false`,
// `prefixItems` with `items: false`, the `anyOf` of a nullable, the `$id`/`$ref` pair of a recursive schema.
// Rather than hand-write expected strings, this runs the original's builders and records their output;
// `crates/dpi-schema/tests/builders.rs` builds the same schemas and compares the JSON, key order included.
//
//   node tools/gen-schema-builders.mjs

import { writeFileSync, mkdirSync } from "node:fs";
import { dirname, join } from "node:path";

const PKG = "/home/malachi/pi/packages/schema";
const OUT = join(import.meta.dirname, "..", "crates/dpi-schema/tests/fixtures/builders.json");

const m = await import(`${PKG}/src/index.ts`);
const { arr, bigint, bool, bytes, int, lit, map, nul, nullable, num, obj, oneOf, opt, recursive, str, tuple, union, unknown, unsafe } = m;

// Each entry: a name the Rust test repeats, and the schema the original emits for it.
const cases = {
	read: obj({
		path: str({ description: "File path", minLength: 1 }),
		offset: opt(int({ minimum: 1 })),
		mode: oneOf(["read", "write"]),
	}),
	leaves: [str(), num(), int(), bool(), nul(), unknown(), lit(3), bytes({ maxLength: 8 })],
	arr: arr(str(), { maxItems: 2 }),
	arrBounds: arr(int(), { minItems: 1, maxItems: 3, uniqueItems: true }),
	map: map(num()),
	tuple: tuple([str(), num()]),
	tupleEmpty: tuple([]),
	nullable: nullable(str()),
	openObject: obj({ a: str() }, { open: true }),
	closedObject: obj({ a: str(), b: opt(num()) }),
	allOptional: obj({ a: opt(str()) }),
	emptyObject: obj({}),
	union: union([
		obj({ kind: lit("text"), text: str() }),
		obj({ kind: lit("image"), url: str(), alt: opt(str()) }),
	]),
	annotations: str({ title: "T", description: "D", examples: ["a"], deprecated: true, default: "x" }),
	numberBounds: num({ minimum: 0, maximum: 10, exclusiveMinimum: -1, exclusiveMaximum: 11, multipleOf: 2 }),
	bigint: bigint({ minimum: 0n }),
	bigintBounds: bigint({ minimum: 0n, maximum: 10n, exclusiveMinimum: -1n, exclusiveMaximum: 11n, multipleOf: 4n }),
	pattern: str({ pattern: "^a+$", format: "email" }),
	recursive: recursive("Tree", (self) => obj({ name: str(), children: arr(self) })),
	unsafe: unsafe({ type: "string", enum: ["low", "high"] }),
	unsafeDefault: unsafe(),
};

mkdirSync(dirname(OUT), { recursive: true });
// A bigint has no JSON form; `1n` is written as `{"$bigint": "1"}` so the Rust side can reconstruct it.
const replacer = (_key, value) => (typeof value === "bigint" ? { $bigint: value.toString() } : value);
writeFileSync(OUT, JSON.stringify(cases, replacer, "\t") + "\n");
console.log(`wrote ${Object.keys(cases).length} builder cases to ${OUT}`);
