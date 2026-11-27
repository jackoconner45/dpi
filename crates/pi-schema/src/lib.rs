// JSON Schema builders and validation for drafts 2020-12 and 7, ported from `@earendil-works/pi-schema`.
//
// A schema compiles once into plain closures, so checking a value allocates nothing for most schemas
// and costs no more than a hand-written predicate. The original's reason for that design is a strict
// Content Security Policy - it never generates code - and this port keeps the same shape for the same
// reason: `Validator::check` is a boxed closure, and `errors()` runs a second walk over the schema only
// for a value that failed.
//
// What maps, and what does not:
//
//   * **Builders.** The original's builders return plain JSON Schema objects *and* carry the static
//     TypeScript type of the values they accept (`Static<typeof S>`). Rust has no equivalent type
//     extraction, so the builders here return [`Schema`] - a JSON Schema value - and nothing more. A
//     caller writing `obj(...)` in Rust already has a Rust type; the builder's value is emitting
//     correct JSON Schema (the `required` list, `additionalProperties: false`, `prefixItems` with
//     `items: false`) and compiling it. [`Schema`] therefore documents the value shapes it accepts in
//     prose, not in the type system.
//   * **Values.** JavaScript values are `unknown`: plain objects, arrays, `Uint8Array`, `bigint` and
//     `undefined` all reach a check. [`Value`] is the equivalent enum, including `Bytes`, `BigInt` and
//     `Undefined`, because the original validates TypeBox schemas that use them.
//   * **Frozen schemas.** The original promises never to modify a schema, and works on frozen ones.
//     A [`Value`] is immutable once built, which gives the same guarantee structurally.
//   * **`format`.** An annotation unless a format table is passed to [`compile`]; the standard checks
//     live behind the `formats` feature.
//   * **Data that JavaScript gets from the engine.** ECMAScript regular expressions come from
//     `src/regex` (a parser and backtracking matcher, no crate), and `String.prototype.normalize` from
//     `src/unicode/nfc.rs`. Their character tables are generated from the engine the original runs on,
//     so classification cannot drift with a crate's Unicode version.
//
// Not ported: `src/typebox-static.ts` (a type-level adapter for TypeBox's TypeScript shapes), and
// `test/typebox-static.test.ts` (its tests). Both are compile-time-only TypeScript constructs; in Rust
// there is no `Static<S>` for them to feed.

pub mod annotations;
pub mod bigint;
pub mod builders;
pub mod checks;
pub mod coerce;
pub mod compiler;
pub mod explain;
pub mod formats;
pub mod jsnum;
pub mod json;
pub mod regex;
pub mod resolver;
pub mod schema;
pub mod unicode;
pub mod url;
pub mod validator;
pub mod value;

pub use builders::{
    Annotations, LengthBounds, NumberBounds, Optional, Property, Schema, arr, big,
    bigint as bigint_schema, bool, bytes, int, integer, lit, map, nul, nullable, num, number, obj,
    one_of, opt, recursive, str, tuple, union, unknown, unsafe_schema,
};
pub use checks::deep_equal as equal;
pub use compiler::Draft;
pub use formats::{FormatCheck as FormatsCheck, Formats};
pub use schema::JsonSchema;
pub use validator::{
    CoercingValidator, CompileOptions, UnresolvedRefs, Validator, compile, compile_coercing,
    compile_default,
};
pub use value::{Object, Value};

/// One failure of a value: where it is (a JSON Pointer, `""` for the value itself), the failing
/// keyword and a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationError {
    /// A JSON Pointer to the failing place, `""` for the value itself. A missing or unknown field is
    /// reported at the field.
    pub path: String,
    /// The keyword that failed, as the original names it (`required`, `minimum`, `$ref`, ...).
    pub keyword: String,
    /// The message, worded exactly as the original words it.
    pub message: String,
}

/// The result of [`Validator::validate`] and [`CoercingValidator::parse`]: the value when it is valid,
/// else the errors of the value that was checked.
#[derive(Clone, Debug)]
pub enum ParseResult {
    /// The value is valid.
    Ok(Value),
    /// The value is invalid, with at least one error.
    Err(Vec<ValidationError>),
}
