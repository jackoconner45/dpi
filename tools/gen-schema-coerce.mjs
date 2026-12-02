// Writes the coercion oracle: what each of the three passes does to a matrix of schema/value pairs.
//
// Coercion is where the port is most likely to drift, because its rules are long and interlock. Rather
// than hand-write expected values, this runs the original's coercer over a generated matrix - every
// `type`, every conversion's inputs, the optional-null rules, the pass ordering where passes disagree,
// and the recursive cases - and records its answer. `crates/dpi-schema/tests/coerce.rs` runs the same
// matrix and compares.
//
//   node tools/gen-schema-coerce.mjs
//
// Output: crates/dpi-schema/tests/fixtures/coerce.json

import { writeFileSync, mkdirSync } from "node:fs";
import { dirname, join } from "node:path";

const PKG = "/home/malachi/pi/packages/schema";
const OUT = join(import.meta.dirname, "..", "crates/dpi-schema/tests/fixtures/coerce.json");

const { compile } = await import(`${PKG}/src/index.ts`);
const { Coercer } = await import(`${PKG}/src/coerce.ts`);
const { Compiler } = await import(`${PKG}/src/compiler.ts`);
const { formats } = await import(`${PKG}/src/formats/index.ts`);

/** Pass 2 alone, which `Coercer.convertOnly` exposes for exactly this. */
function convert(schema, value) {
	return new Coercer(new Compiler(schema, { formats }, false), schema).convertOnly(value);
}

/** All three passes, which is what `compile(schema, { coerce: true }).coerce` runs. */
function coerce(schema, value) {
	return compile(schema, { coerce: true, formats }).coerce(value);
}

const cases = [];

function add(label, schema, value, fn = coerce) {
	let result;
	let error = null;
	try {
		result = fn(schema, value);
	} catch (e) {
		error = String(e);
	}
	cases.push({ label, schema, value: encode(value), expected: encode(result), error });
}

// A bigint, undefined and NaN have no JSON form; they are tagged so the Rust side can rebuild them.
function encode(value) {
	if (typeof value === "bigint") return { $bigint: value.toString() };
	if (value === undefined) return { $undefined: true };
	if (typeof value === "number" && !Number.isFinite(value)) {
		return { $number: Number.isNaN(value) ? "NaN" : value > 0 ? "Infinity" : "-Infinity" };
	}
	if (Array.isArray(value)) return value.map(encode);
	if (value instanceof Uint8Array) return { $bytes: [...value] };
	if (value && typeof value === "object") {
		return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, encode(item)]));
	}
	return value;
}

// Every `type` with every kind of value: the conversion rules' whole surface.
const values = [null, undefined, true, false, 0, 1, -1, 3.7, -3.7, "", "0", "1", "42", "3.5", "-3.5", "true", "false", "null", "undefined", "12n", "12.9", "x", [], [1], {}, { a: 1 }];
for (const type of ["string", "number", "integer", "boolean", "null", "bigint", "undefined", "array", "object"]) {
	for (const value of values) add(`${type} <- ${JSON.stringify(encode(value))}`, { type }, value);
}

// const and enum take a member the value converts to.
for (const literal of [1, 0, -1, "1", "x", "", true, false, null]) {
	for (const value of [1, 0, -1, "1", "0", "", "true", "false", "null", null, true, false, 2]) {
		add(`const ${JSON.stringify(literal)} <- ${JSON.stringify(value)}`, { const: literal }, value);
	}
}
for (const members of [[1, 2, "hello"], ["1", "2"], [true, false], [null, 0], [1, "1"]]) {
	for (const value of [1, 2, "1", "2", "hello", true, false, null, 0, "true"]) {
		add(`enum ${JSON.stringify(members)} <- ${JSON.stringify(value)}`, { enum: members }, value);
	}
}

// Arrays: the wrap, the item conversion, the tuple that never wraps.
for (const value of ["1", null, [1, "2"], [], 5]) {
	add(`array of number <- ${JSON.stringify(value)}`, { type: "array", items: { type: "number" } }, value);
	add(`tuple <- ${JSON.stringify(value)}`, { type: "array", prefixItems: [{ type: "number" }, { type: "boolean" }] }, value);
	add(`array no items <- ${JSON.stringify(value)}`, { type: "array" }, value);
}

// Objects: properties, patterns, additional, and the undefined-property rule.
const objectSchema = {
	type: "object",
	properties: { a: { type: "number" }, b: { type: "boolean" } },
	patternProperties: { "^n_": { type: "integer" } },
	additionalProperties: { type: "string" },
};
for (const value of [{ a: "1", b: "true", n_x: "2", other: 7 }, { a: "x" }, {}, { b: null }]) {
	add(`object <- ${JSON.stringify(value)}`, objectSchema, value);
}

// Unions: one branch accepts, else the first branch's conversion the union accepts.
for (const schema of [
	{ anyOf: [{ type: "number" }, { type: "null" }] },
	{ oneOf: [{ type: "boolean" }, { type: "number" }] },
	{ allOf: [{ type: "object", properties: { a: { type: "number" } } }, { type: "object", properties: { b: { type: "boolean" } } }] },
]) {
	for (const value of ["42", "null", "1", null, { a: "1", b: "true" }]) {
		add(`union ${JSON.stringify(schema)} <- ${JSON.stringify(value)}`, schema, value);
		add(`union ${JSON.stringify(schema)} <- ${JSON.stringify(value)} (pass 2 only)`, schema, value, convert);
	}
}

// Optional nulls (pass 1) and the ordering where the passes disagree.
add("optional null dropped", { type: "object", properties: { name: { type: "string" } }, required: [] }, { name: null });
add("optional null kept for a ref", { type: "object", properties: { v: { $ref: "#/$defs/v" } }, $defs: { v: { anyOf: [{ type: "number" }, { type: "null" }] } } }, { v: null });
add("required null becomes 'null'", { type: "object", properties: { s: { type: "string" } }, required: ["s"] }, { s: null });
add("nested optional nulls", { type: "array", items: { type: "object", properties: { n: { type: "integer" } } } }, [{ n: null }]);
add("empty string to number", { type: "number" }, "");
add("'1' to boolean", { type: "boolean" }, "1");
add("'42.1' to integer truncates", { type: "integer" }, "42.1");
add("type array keeps a matching value", { type: ["number", "string"] }, "1");
add("type array takes the first coercible type", { type: ["boolean", "number"] }, "2");
add("type array integer or null", { type: ["integer", "null"] }, "5");
add("nullable array with items", { type: ["array", "null"], items: { type: "string" } }, null);

// Recursive schemas: the re-entry guard, the memo, and the value left unchanged when it cannot convert.
const tree = {
	type: "object",
	properties: { t: { $ref: "#/$defs/Tree" } },
	$defs: { Tree: { anyOf: [{ type: "string" }, { type: "array", items: { $ref: "#/$defs/Tree" } }] } },
};
for (const value of [{ t: ["a", ["b"]] }, { t: 5 }, { t: [5] }, { t: {} }, { t: { a: 1 } }]) {
	add(`recursive tree <- ${JSON.stringify(value)}`, tree, value);
}
const json = {
	type: "object",
	properties: { data: { $ref: "#/$defs/Json" } },
	required: ["data"],
	$defs: {
		Json: {
			anyOf: [
				{ type: "string" },
				{ type: "number" },
				{ type: "boolean" },
				{ type: "array", items: { $ref: "#/$defs/Json" } },
				{ type: "object", additionalProperties: { $ref: "#/$defs/Json" } },
			],
		},
	},
};
for (const value of [{ data: { a: [1, null] } }, { data: [1, "2", null] }]) {
	add(`recursive json <- ${JSON.stringify(value)}`, json, value);
}
add(
	"scalar or array that refers to itself",
	{ type: "object", properties: { value: { anyOf: [{ type: "number" }, { type: "array", items: { $ref: "#/properties/value" } }] } }, required: ["value"] },
	{ value: "42" },
);
add(
	"scalar or array that refers to itself, nested",
	{ type: "object", properties: { value: { anyOf: [{ type: "number" }, { type: "array", items: { $ref: "#/properties/value" } }] } }, required: ["value"] },
	{ value: ["1", ["2"]] },
);

// `$ref` followed at the root, and a relative ref against a registered document.
add("ref at the root", { type: "object", properties: { item: { $ref: "#/$defs/item" } }, $defs: { item: { type: "object", properties: { id: { type: "integer" } } } } }, { item: { id: "7" } });

// The TypeBox conversion tests' own matrix, reduced to the JSON-representable cases: every scalar to every
// scalar, so the conversion table is checked exhaustively rather than case by case.
for (const target of ["string", "number", "integer", "boolean", "null"]) {
	for (const value of values) {
		if (typeof value === "object" && value !== null) continue;
		add(`convert ${target} <- ${JSON.stringify(encode(value))}`, { type: target }, value, convert);
	}
}

mkdirSync(dirname(OUT), { recursive: true });
writeFileSync(OUT, JSON.stringify({ cases }, null, "\t") + "\n");
console.log(`wrote ${cases.length} coercion cases to ${OUT}`);
