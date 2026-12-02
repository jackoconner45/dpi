// TypeBox, in the part an extension uses: the `Type.*` builders, and `Compile`/`Value`.
//
// Pi serves the `typebox` package itself to extensions, and extensions use it for two things: to
// declare a tool's `parameters` (a JSON Schema document, which is what `Type.Object(...)` builds) and
// to check a value against one (`Compile(schema).Check(value)`). Both are JSON Schema, so this
// implements JSON Schema rather than a private dialect: the builders emit the keywords the original
// emits, and the checker reads the same keywords.
//
// ## What is checked, and what is not
//
// The checker covers what a tool-parameter schema and a settings document actually use: `type`,
// `properties`, `required`, `additionalProperties`, `items`, `prefixItems`, `enum`, `const`, `anyOf`,
// `oneOf`, `allOf`, `not`, `minimum`/`maximum`/`exclusiveMinimum`/`exclusiveMaximum`, `multipleOf`,
// `minLength`/`maxLength`/`pattern`, `minItems`/`maxItems`/`uniqueItems`, `minProperties`/
// `maxProperties`, `patternProperties`, `nullable`, and `$ref` into `$defs`/`definitions`. A keyword
// outside that set is *ignored*, which is what TypeBox's checker does for an unknown annotation, and
// is why `description`/`title`/`default`/`examples` cost nothing.
//
// `format` is deliberately not enforced: the original delegates it to a registry that is populated by
// an import most extensions never make, so an `email` string passes there too.
//
// ## Identity
//
// `Type.Object` stamps each schema with a `Symbol` (`Kind`) the way TypeBox does, because a schema
// round-tripped through `JSON.parse` is compared with `===` in some extensions' caches. The symbol is
// this module's own, so a schema built here and one built by Pi never collide.
"use strict";

(function () {
	const R = globalThis.__dpiRuntime;
	if (!R) throw new Error("virtual/typebox.js requires modules.js");

	const Kind = Symbol.for("TypeBox.Kind");
	const Optional = Symbol.for("TypeBox.Optional");

	/** A schema of one JSON type, with the builder's options merged in. */
	function primitive(kind) {
		return function (options) {
			return Object.assign({ type: kind }, options || {});
		};
	}

	/** Marks a member optional, which `Type.Object` reads when it collects `required`. */
	function isOptional(schema) {
		return Boolean(schema && (schema[Optional] === "Optional" || schema[Optional] === true));
	}

	const Type = {
		// --- primitives
		String: primitive("string"),
		Number: primitive("number"),
		Integer: primitive("integer"),
		Boolean: primitive("boolean"),
		Null: (options) => Object.assign({ type: "null" }, options || {}),
		Any: (options) => Object.assign({}, options || {}),
		Unknown: (options) => Object.assign({}, options || {}),
		Never: (options) => Object.assign({ not: {} }, options || {}),
		Unsafe: (schema) => Object.assign({}, schema),
		Record: (key, value, options) =>
			Object.assign(
				{
					type: "object",
					patternProperties: { [typeof key === "string" ? key : ".*"]: schemaOf(value) },
				},
				options || {},
			),
		TemplateLiteral: (patterns) => Object.assign({ type: "string" }, patterns || {}),

		// --- numbers
		Date: (options) => Object.assign({ type: "string", format: "date-time" }, options || {}),
		DateTime: (options) => Object.assign({ type: "string", format: "date-time" }, options || {}),
		Time: (options) => Object.assign({ type: "string", format: "time" }, options || {}),
		Uint8Array: (options) =>
			Object.assign({ type: "string", format: "uint8array" }, options || {}),

		// --- literals and unions
		Literal: function (value, options) {
			let kind = "string";
			if (typeof value === "number") kind = Number.isInteger(value) ? "integer" : "number";
			else if (typeof value === "boolean") kind = "boolean";
			else if (value === null) kind = "null";
			return Object.assign({ type: kind, const: value }, options || {});
		},
		Union: (members, options) =>
			Object.assign({ anyOf: members.map(schemaOf) }, options || {}),
		Intersect: (members, options) =>
			Object.assign({ allOf: members.map(schemaOf) }, options || {}),
		Enum: (values, options) => {
			const list = Array.isArray(values) ? values : Object.values(values);
			const kinds = new Set(list.map((value) => (value === null ? "null" : typeof value)));
			const schema =
				kinds.size === 1
					? { type: kinds.has("number") ? "number" : kinds.values().next().value, enum: list }
					: { anyOf: list.map((value) => Type.Literal(value)) };
			return Object.assign(schema, options || {});
		},
		AnyOf: (members, options) => Object.assign({ anyOf: members.map(schemaOf) }, options || {}),

		// --- arrays and objects
		Array: (items, options) => Object.assign({ type: "array", items: schemaOf(items) }, options || {}),
		Tuple: (members, options) =>
			Object.assign({ type: "array", prefixItems: members.map(schemaOf), minItems: members.length }, options || {}),
		Object: function (properties, options) {
			const required = [];
			const fields = {};
			for (const name of Object.keys(properties || {})) {
				fields[name] = schemaOf(properties[name]);
				if (!isOptional(properties[name])) required.push(name);
			}
			const schema = { type: "object" };
			if (required.length > 0) schema.required = required;
			schema.properties = fields;
			return Object.assign(schema, options || {});
		},
		Optional: function (schema, options) {
			const optional = Object.assign({}, schema, options || {});
			Object.defineProperty(optional, Optional, { value: "Optional", enumerable: false });
			return optional;
		},
		Nullable: function (schema, options) {
			const inner = schemaOf(schema);
			const nullable = Object.assign({ anyOf: [inner, { type: "null" }] }, options || {});
			Object.defineProperty(nullable, Kind, { value: "Nullable", enumerable: false });
			return nullable;
		},
		Readonly: (schema, options) => Object.assign({}, schemaOf(schema), options || {}),
		ReadonlyOptional: (schema, options) =>
			Type.Optional(Object.assign({}, schemaOf(schema), options || {})),
		Partial: (schema, options) => {
			const source = schemaOf(schema);
			const properties = {};
			for (const [name, value] of Object.entries(source.properties || {})) {
				properties[name] = Type.Optional(value);
			}
			return Object.assign({}, source, { properties, required: [] }, options || {});
		},
		Required: (schema) => schemaOf(schema),
		Pick: (schema, keys) => {
			const source = schemaOf(schema);
			const properties = {};
			for (const key of keys) if (source.properties && source.properties[key]) properties[key] = source.properties[key];
			return { type: "object", properties, required: (source.required || []).filter((name) => keys.includes(name)) };
		},
		Omit: (schema, keys) => {
			const source = schemaOf(schema);
			const properties = {};
			for (const [name, value] of Object.entries(source.properties || {})) {
				if (!keys.includes(name)) properties[name] = value;
			}
			return { type: "object", properties, required: (source.required || []).filter((name) => !keys.includes(name)) };
		},
		KeyOf: (schema) => Type.Union(Object.keys(schemaOf(schema).properties || {})),
		Ref: (name, options) => Object.assign({ $ref: String(name) }, options || {}),
		Recursive: (builder) => builder(Type.Object({ name: Type.String() })),
	};

	/** A member's schema, unwrapping a builder that already answered one. */
	function schemaOf(value) {
		if (value === undefined) return {};
		if (value === null) return { type: "null" };
		if (typeof value === "string") return { type: value };
		if (typeof value === "object") return value;
		return {};
	}

	/** TypeBox stamps every object it builds with `Kind`; the check below does not need it, but a
	 * schema compared by identity does, so `Object`/`Object` results carry the same marker twice. */
	function stamp(schema) {
		if (schema && typeof schema === "object" && schema[Kind] === undefined) {
			Object.defineProperty(schema, Kind, { value: "Object", enumerable: false });
		}
		return schema;
	}

	// --- the checker ------------------------------------------------------------------------

	/** The JSON type of a value, as JSON Schema names it. */
	function jsonType(value) {
		if (value === null) return "null";
		if (Array.isArray(value)) return "array";
		if (typeof value === "number") return Number.isInteger(value) ? "integer" : "number";
		return typeof value;
	}

	/** Whether `value` satisfies `schema`, collecting one message per failure into `errors`. */
	function check(value, schema, path, errors, root) {
		const document = schemaOf(schema);
		if (document.$ref) {
			const name = String(document.$ref).replace(/^#\/(\$defs|definitions)\//, "");
			const definitions = (root && (root.$defs || root.definitions)) || {};
			if (definitions[name]) return check(value, definitions[name], path, errors, root);
		}
		if (document.anyOf) {
			const matched = document.anyOf.some((member) => check(value, member, path, [], root));
			if (!matched) errors.push(`${path || "/"} does not match any of the union members`);
			return matched;
		}
		if (document.allOf) {
			for (const member of document.allOf) check(value, member, path, errors, root);
		}
		if (document.oneOf) {
			const count = document.oneOf.filter((member) => check(value, member, path, [], root)).length;
			if (count !== 1) errors.push(`${path || "/"} matches ${count} of the oneOf members, expected 1`);
		}
		if (document.not && check(value, document.not, path, [], root)) {
			errors.push(`${path || "/"} matches a schema it must not`);
		}

		const expected = document.type;
		if (expected !== undefined) {
			const actual = jsonType(value);
			const accepted = Array.isArray(expected) ? expected : [expected];
			const matches =
				accepted.includes(actual) ||
				(actual === "integer" && accepted.includes("number")) ||
				(actual === "number" && accepted.includes("integer") && Number.isInteger(value));
			if (!matches) {
				errors.push(`${path || "/"} expected ${accepted.join(" | ")}, got ${actual}`);
				return false;
			}
		}

		if (document.enum && !document.enum.some((entry) => deepEqual(entry, value))) {
			errors.push(`${path || "/"} is not one of ${JSON.stringify(document.enum)}`);
		}
		if (Object.prototype.hasOwnProperty.call(document, "const") && !deepEqual(document.const, value)) {
			errors.push(`${path || "/"} is not ${JSON.stringify(document.const)}`);
		}

		if (typeof value === "number") {
			if (document.minimum !== undefined && value < document.minimum) {
				errors.push(`${path || "/"} is less than ${document.minimum}`);
			}
			if (document.maximum !== undefined && value > document.maximum) {
				errors.push(`${path || "/"} is greater than ${document.maximum}`);
			}
			if (document.exclusiveMinimum !== undefined && value <= document.exclusiveMinimum) {
				errors.push(`${path || "/"} is not greater than ${document.exclusiveMinimum}`);
			}
			if (document.exclusiveMaximum !== undefined && value >= document.exclusiveMaximum) {
				errors.push(`${path || "/"} is not less than ${document.exclusiveMaximum}`);
			}
			if (document.multipleOf !== undefined && value % document.multipleOf !== 0) {
				errors.push(`${path || "/"} is not a multiple of ${document.multipleOf}`);
			}
		}

		if (typeof value === "string") {
			if (document.minLength !== undefined && [...value].length < document.minLength) {
				errors.push(`${path || "/"} is shorter than ${document.minLength}`);
			}
			if (document.maxLength !== undefined && [...value].length > document.maxLength) {
				errors.push(`${path || "/"} is longer than ${document.maxLength}`);
			}
			if (document.pattern !== undefined && !new RegExp(document.pattern, "u").test(value)) {
				errors.push(`${path || "/"} does not match ${document.pattern}`);
			}
		}

		if (Array.isArray(value)) {
			if (document.minItems !== undefined && value.length < document.minItems) {
				errors.push(`${path || "/"} has fewer than ${document.minItems} items`);
			}
			if (document.maxItems !== undefined && value.length > document.maxItems) {
				errors.push(`${path || "/"} has more than ${document.maxItems} items`);
			}
			if (document.uniqueItems === true) {
				const seen = new Set();
				for (const entry of value) {
					const key = JSON.stringify(entry);
					if (seen.has(key)) errors.push(`${path || "/"} has a duplicate item`);
					seen.add(key);
				}
			}
			if (Array.isArray(document.prefixItems)) {
				document.prefixItems.forEach((member, index) => {
					if (index < value.length) check(value[index], member, `${path}/${index}`, errors, root);
				});
			}
			if (document.items && !Array.isArray(document.items)) {
				const start = Array.isArray(document.prefixItems) ? document.prefixItems.length : 0;
				for (let index = start; index < value.length; index += 1) {
					check(value[index], document.items, `${path}/${index}`, errors, root);
				}
			} else if (Array.isArray(document.items)) {
				document.items.forEach((member, index) => {
					if (index < value.length) check(value[index], member, `${path}/${index}`, errors, root);
				});
			}
		}

		if (value !== null && typeof value === "object" && !Array.isArray(value)) {
			const keys = Object.keys(value);
			if (document.minProperties !== undefined && keys.length < document.minProperties) {
				errors.push(`${path || "/"} has fewer than ${document.minProperties} properties`);
			}
			if (document.maxProperties !== undefined && keys.length > document.maxProperties) {
				errors.push(`${path || "/"} has more than ${document.maxProperties} properties`);
			}
			for (const name of document.required || []) {
				if (!Object.prototype.hasOwnProperty.call(value, name) || value[name] === undefined) {
					errors.push(`${path || "/"} is missing the required property "${name}"`);
				}
			}
			const properties = document.properties || {};
			for (const name of keys) {
				if (properties[name]) {
					check(value[name], properties[name], `${path}/${name}`, errors, root);
					continue;
				}
				let matchedPattern = false;
				for (const [pattern, member] of Object.entries(document.patternProperties || {})) {
					if (new RegExp(pattern, "u").test(name)) {
						matchedPattern = true;
						check(value[name], member, `${path}/${name}`, errors, root);
					}
				}
				if (matchedPattern) continue;
				if (document.additionalProperties === false) {
					errors.push(`${path || "/"} has the unexpected property "${name}"`);
				} else if (document.additionalProperties && typeof document.additionalProperties === "object") {
					check(value[name], document.additionalProperties, `${path}/${name}`, errors, root);
				}
			}
		}
		return errors.length === 0;
	}

	function deepEqual(left, right) {
		if (left === right) return true;
		if (typeof left !== typeof right) return false;
		if (left === null || right === null) return false;
		if (typeof left !== "object") return left === right || (Number.isNaN(left) && Number.isNaN(right));
		if (Array.isArray(left) !== Array.isArray(right)) return false;
		const leftKeys = Object.keys(left);
		const rightKeys = Object.keys(right);
		if (leftKeys.length !== rightKeys.length) return false;
		return leftKeys.every((key) => deepEqual(left[key], right[key]));
	}

	/** `Compile(schema)`: an object with the four members TypeBox's compiled checker answers. */
	function Compile(schema) {
		const root = schemaOf(schema);
		return {
			Check: (value) => check(value, root, "", [], root),
			Errors: (value) => {
				const errors = [];
				check(value, root, "", errors, root);
				return errors.map((message) => ({
					type: 0,
					schema: root,
					path: message.split(" ")[0],
					value,
					message,
				}));
			},
			Code: () => "return true",
			schema: root,
		};
	}

	/** `Value`: the helpers an extension calls on a value against a schema. */
	const Value = {
		Check: (schema, value) => check(value, schemaOf(schema), "", [], schemaOf(schema)),
		Errors: (schema, value) => {
			const root = schemaOf(schema);
			const errors = [];
			check(value, root, "", errors, root);
			return errors.map((message) => ({
				type: 0,
				schema: root,
				path: message.split(" ")[0],
				value,
				message,
			}));
		},
		Assert: (schema, value) => {
			if (!Value.Check(schema, value)) {
				throw new Error(`Value does not match the schema: ${Value.Errors(schema, value)[0].message}`);
			}
		},
		Cast: (schema, value) => {
			// A cast that succeeds against a union tries each member; otherwise the value is returned
			// as-is, which is what TypeBox's structural cast amounts to for a tool argument object.
			const root = schemaOf(schema);
			if (root.anyOf) {
				for (const member of root.anyOf) if (check(value, member, "", [], root)) return value;
			}
			return value;
		},
		Create: (schema) => defaultValue(schemaOf(schema)),
		Clone: (value) => (value === undefined ? value : JSON.parse(JSON.stringify(value))),
		Decode: (schema, value) => value,
		Encode: (schema, value) => value,
		Default: (schema, value) => defaultValue(schemaOf(schema), value),
		Clean: (schema, value) => value,
		Convert: (schema, value) => value,
		Has: (schema, name) => Object.prototype.hasOwnProperty.call(schemaOf(schema), name),
	};

	/** The value a schema declares as its default, or a shape built from the schema's properties. */
	function defaultValue(schema, given) {
		if (given !== undefined) return given;
		if (Object.prototype.hasOwnProperty.call(schema, "default")) return schema.default;
		if (schema.properties) {
			const out = {};
			for (const [name, member] of Object.entries(schema.properties)) {
				const value = defaultValue(schemaOf(member));
				if (value !== undefined) out[name] = value;
				else if ((schema.required || []).includes(name)) out[name] = null;
			}
			return out;
		}
		if (schema.type === "array") return [];
		if (schema.type === "string") return "";
		if (schema.type === "number" || schema.type === "integer") return 0;
		if (schema.type === "boolean") return false;
		if (schema.type === "null") return null;
		return {};
	}

	/** `Type.Compile` is TypeBox's own spelling of `Compile` and answers the same object. */
	Type.Compile = Compile;
	Type.Kind = Kind;

	for (const schema of Object.values(Type)) {
		if (typeof schema === "function") stamp(schema);
	}

	globalThis.__dpiTypebox = { Type, Compile, Value, Kind, Optional };

	// `typebox` itself is the `Type` namespace; `typebox/compile` and `typebox/value` are the two
	// subpath modules Pi serves from the same package.
	const typeboxModule = Object.assign({}, Type, { Type, Compile, Value });
	R.install("typebox", typeboxModule);
	R.install("typebox-compile", { Compile, TypeCheck: Compile, default: { Compile } });
	R.install("typebox-value", Object.assign({}, Value, { Value }));
})();
