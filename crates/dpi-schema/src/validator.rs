// compile(): a schema to a Validator, whose `check` is the fast boolean path and whose `errors` explains
// a failure.
//
// The validator keeps its compiler: `errors()` and the coercion passes compile subschemas on demand, and a
// validator with coercion builds its coercer on the first `coerce()` or `parse()`. A validator whose values
// always pass never runs either, which is why both are built lazily.

use std::cell::RefCell;
use std::rc::Rc;

use crate::checks::Check;
use crate::coerce::Coercer;
use crate::compiler::{CompileFailure, Compiler, Draft};
use crate::explain::Explainer;
use crate::formats::Formats;
use crate::resolver::Resolver;
use crate::schema::{CompileError, JsonSchema};
use crate::value::Value;
use crate::{ParseResult, ValidationError};

/// Options of [`compile`].
#[derive(Clone, Default)]
pub struct CompileOptions {
    /// The draft whose semantics apply: 2020-12 (the default) or 7.
    pub draft: Option<Draft>,
    /// Format checks by name. Without them `format` is an annotation, as draft 2020-12 specifies.
    pub formats: Option<Rc<Formats>>,
    /// Schemas by URI, for `$ref`s to other documents.
    pub schemas: Vec<(String, JsonSchema)>,
    /// Whether to add `coerce()` and `parse()`.
    pub coerce: bool,
    /// What a `$ref` that names nothing does.
    pub unresolved_refs: UnresolvedRefs,
}

/// What a `$ref` that names nothing does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UnresolvedRefs {
    /// Fail the compile, which is the original's default.
    #[default]
    Throw,
    /// Compile the reference as `false`, so only values at that place fail, with the error
    /// `unresolved reference <ref>`.
    Reject,
}

impl CompileOptions {
    /// The default options.
    pub fn new() -> CompileOptions {
        CompileOptions::default()
    }

    /// Sets the draft.
    pub fn draft(mut self, draft: Draft) -> CompileOptions {
        self.draft = Some(draft);
        self
    }

    /// Sets the format checks.
    pub fn formats(mut self, formats: Rc<Formats>) -> CompileOptions {
        self.formats = Some(formats);
        self
    }

    /// Registers a document for `$ref`s to it.
    pub fn schema(
        mut self,
        uri: impl Into<String>,
        schema: impl Into<JsonSchema>,
    ) -> CompileOptions {
        self.schemas.push((uri.into(), schema.into()));
        self
    }

    /// Adds `coerce()` and `parse()`.
    pub fn coerce(mut self, coerce: bool) -> CompileOptions {
        self.coerce = coerce;
        self
    }

    /// Makes an unresolved `$ref` reject values instead of failing the compile.
    pub fn unresolved_refs(mut self, unresolved: UnresolvedRefs) -> CompileOptions {
        self.unresolved_refs = unresolved;
        self
    }

    fn resolver_of(&self, schema: &JsonSchema, dynamic_unused: bool) -> Resolver {
        let _ = dynamic_unused;
        Resolver::new(
            schema.clone(),
            self.draft.unwrap_or(Draft::Draft2020_12),
            self.schemas.clone(),
            self.unresolved_refs == UnresolvedRefs::Reject,
        )
    }
}

/// Compiles `schema` into a [`Validator`].
///
/// Fails if the schema is malformed or a `$ref` names nothing (register other documents with
/// [`CompileOptions::schema`]). The schema is read, never modified.
pub fn compile(
    schema: impl Into<JsonSchema>,
    options: &CompileOptions,
) -> Result<Validator, CompileError> {
    let schema = schema.into();
    let compiler = build_compiler(&schema, options)?;
    let check = match compiler.root() {
        Ok(check) => check,
        Err(failure) => return Err(CompileError::from(failure)),
    };
    Ok(Validator {
        schema,
        compiler: Rc::new(compiler),
        check,
        explainer: RefCell::new(None),
        coercer: RefCell::new(None),
    })
}

/// Compiles `schema` with default options.
pub fn compile_default(schema: impl Into<JsonSchema>) -> Result<Validator, CompileError> {
    compile(schema, &CompileOptions::default())
}

/// Compiles `schema` into a [`CoercingValidator`], with `coerce` enabled whatever the options say.
pub fn compile_coercing(
    schema: impl Into<JsonSchema>,
    options: &CompileOptions,
) -> Result<CoercingValidator, CompileError> {
    compile(schema, options).map(CoercingValidator::from_validator)
}

/// The compiler for `schema`: the plain one, or the one tracking the dynamic scope when the schema has a
/// bookended `$dynamicRef` (which the plain compile reports as a restart).
fn build_compiler(schema: &JsonSchema, options: &CompileOptions) -> Result<Compiler, CompileError> {
    let plain = Compiler::new(
        schema.clone(),
        options.resolver_of(schema, false),
        options.formats.clone(),
        false,
    );
    match plain.root() {
        Err(CompileFailure::Restart) => Ok(Compiler::new(
            schema.clone(),
            options.resolver_of(schema, true),
            options.formats.clone(),
            true,
        )),
        _ => Ok(plain),
    }
}

/// A coercing validator: one compiled with `coerce: true`.
///
/// The original has a separate `CoercingValidator` subclass; here the coercing capability is on the
/// validator itself (built on the first `coerce()`), and this wrapper is what a caller who wants only the
/// coercing surface holds.
pub struct CoercingValidator {
    inner: Validator,
}

impl CoercingValidator {
    /// Wraps a validator, exposing only the coercing surface.
    pub fn from_validator(inner: Validator) -> CoercingValidator {
        CoercingValidator { inner }
    }

    /// `value` coerced towards the schema.
    pub fn coerce(&self, value: &Value) -> Value {
        self.inner.coerce(value)
    }

    /// Pass 2 alone, as TypeBox's `Value.Convert`.
    pub fn convert_only(&self, value: &Value) -> Value {
        self.inner.convert_only(value)
    }

    /// Coerces `value`, then checks it.
    pub fn parse(&self, value: &Value) -> ParseResult {
        self.inner.parse(value)
    }

    /// Whether `value` is valid, without coercing it first.
    pub fn check(&self, value: &Value) -> bool {
        self.inner.check(value)
    }

    /// Why `value` is invalid, without coercing it first.
    pub fn errors(&self, value: &Value) -> Vec<ValidationError> {
        self.inner.errors(value)
    }

    /// `value` itself when it is valid, else its errors, without coercion.
    pub fn validate(&self, value: &Value) -> ParseResult {
        self.inner.validate(value)
    }
}

/// A compiled schema.
///
/// `check` is the fast path: a boolean, no allocations for most schemas. `errors` explains a failure and
/// returns `[]` for a valid value; it is built on the first failure and kept. `validate` combines the two
/// without changing the value.
pub struct Validator {
    schema: JsonSchema,
    compiler: Rc<Compiler>,
    check: Check,
    /// Built on the first failure.
    explainer: RefCell<Option<Explainer>>,
    /// Built on the first `coerce()`.
    coercer: RefCell<Option<Coercer>>,
}

impl Validator {
    /// Whether `value` is valid.
    pub fn check(&self, value: &Value) -> bool {
        (self.check)(value)
    }

    /// The compiled boolean check, which a caller may keep and call without its validator.
    pub fn check_fn(&self) -> Check {
        Rc::clone(&self.check)
    }

    /// The schema this validator compiled.
    pub fn schema(&self) -> &JsonSchema {
        &self.schema
    }

    /// Why `value` is invalid: one error per failing keyword, `[]` when it is valid.
    pub fn errors(&self, value: &Value) -> Vec<ValidationError> {
        if self.check(value) {
            return Vec::new();
        }
        let mut explainer = self.explainer.borrow_mut();
        let explainer = explainer.get_or_insert_with(|| {
            // The explainer compiles subschemas on demand, which is why it needs the compiler rather than
            // the root check.
            let mut fresh = Explainer::new(Rc::clone(&self.compiler), self.schema.clone());
            fresh.prepare();
            fresh
        });
        explainer.errors(value)
    }

    /// `value` itself when it is valid, else its errors: `check` and `errors` in one result, without
    /// coercion.
    pub fn validate(&self, value: &Value) -> ParseResult {
        if self.check(value) {
            ParseResult::Ok(value.clone())
        } else {
            ParseResult::Err(self.errors(value))
        }
    }

    /// `value` coerced towards the schema.
    ///
    /// Only the changed paths are copied; `value` comes back itself when nothing changes, and is never
    /// modified. Values that cannot be coerced stay as they are.
    pub fn coerce(&self, value: &Value) -> Value {
        let mut coercer = self.coercer.borrow_mut();
        let coercer = coercer
            .get_or_insert_with(|| Coercer::new(Rc::clone(&self.compiler), self.schema.clone()));
        coercer.coerce(value)
    }

    /// Coerces `value`, then checks it: the coerced value when it is valid, else its errors.
    pub fn parse(&self, value: &Value) -> ParseResult {
        self.validate(&self.coerce(value))
    }

    /// Pass 2 alone, as TypeBox's `Value.Convert`.
    ///
    /// Exposed because it is a distinct public behaviour of the package (the TypeBox conversion tests run
    /// it alone), and because the coercion oracle compares both.
    pub fn convert_only(&self, value: &Value) -> Value {
        let mut coercer = self.coercer.borrow_mut();
        let coercer = coercer
            .get_or_insert_with(|| Coercer::new(Rc::clone(&self.compiler), self.schema.clone()));
        coercer.convert_only(value)
    }
}
