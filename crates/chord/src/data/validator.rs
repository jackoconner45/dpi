// Compiled checks: a Chord-owned schema's compiled validator, and the `invalid` error of a failed check.
//
// A schema compiles on first use and the validator is kept by the schema's owner: the original keeps it
// in a `WeakMap` keyed by the owner, and here the owner is a Chord struct (`Snapshot`, `ParamsData`) that
// has a slot for it, so nothing can outlive its owner and nothing needs a weak handle (see
// `crate::cache`).
//
// A first compile counts `chord.data.compilations`, a check counts `chord.data.validations`, and a
// failed check's explanation counts `chord.data.walks`: the cost counters of design §30.
//
// `format` is an annotation (the schema switch decided it): no format checks are compiled in.

use std::cell::OnceCell;
use std::rc::Rc;

use dpi_schema::{CompileOptions, JsonSchema, Validator, compile};

use crate::context::Context;
use crate::data::errors::{ChordError, InvalidReason};
use crate::metrics::{count_compilation, count_validation};

/// A schema's validator slot: filled on first use, then read.
///
/// `OnceCell` is not `Sync`, which matches the rest of the crate: one thread owns a host's objects.
/// Cloning shares the slot's contents once it is filled, so a copy of a snapshot does not compile its
/// schema again.
#[derive(Clone, Default)]
pub struct ValidatorCache {
    slot: OnceCell<Rc<Validator>>,
}

impl ValidatorCache {
    /// An empty slot.
    pub const fn new() -> ValidatorCache {
        ValidatorCache {
            slot: OnceCell::new(),
        }
    }

    /// The validator of `schema`, compiled on the first call and counted then.
    pub fn get(&self, schema: &JsonSchema, context: &Context) -> Rc<Validator> {
        if let Some(validator) = self.slot.get() {
            return Rc::clone(validator);
        }
        count_compilation(context);
        let compiled = compile(schema.clone(), &CompileOptions::default())
            .expect("a Chord-owned snapshot is a schema the compiler accepts");
        let validator = Rc::new(compiled);
        // A second thread cannot race here: a `ValidatorCache` is not shared across threads.
        let _ = self.slot.set(Rc::clone(&validator));
        validator
    }

    /// Whether a validator has been compiled: the cost tests' view.
    pub fn is_compiled(&self) -> bool {
        self.slot.get().is_some()
    }
}

/// What a failed check is reported as: `invalid/args`, `invalid/params` or `invalid/host_address`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckReason {
    /// A method's arguments.
    Args,
    /// A get's params.
    Params,
    /// An address's params, or a `hostAddress`'s result.
    HostAddress,
}

impl CheckReason {
    /// The reason as the wire spells it, and as a message starts with.
    pub fn as_str(self) -> &'static str {
        match self {
            CheckReason::Args => "args",
            CheckReason::Params => "params",
            CheckReason::HostAddress => "host_address",
        }
    }

    /// The `InvalidReason` this check reports.
    pub fn invalid_reason(self) -> InvalidReason {
        match self {
            CheckReason::Args => InvalidReason::Args,
            CheckReason::Params => InvalidReason::Params,
            CheckReason::HostAddress => InvalidReason::HostAddress,
        }
    }
}

/// Checks `value` against `validator`; a failure is `invalid/<reason>` naming the first error's path.
///
/// The message is `args/path: message`, the path a JSON Pointer, and the value itself is `/`, which the
/// original writes as an empty message prefix: `args: expected string`, not `args/: expected string`.
pub fn check(
    validator: &Rc<Validator>,
    value: &dpi_schema::Value,
    reason: CheckReason,
    context: &Context,
) -> Result<(), ChordError> {
    count_validation(context);
    if validator.check(value) {
        return Ok(());
    }
    Err(failed_check(validator, value, reason, context))
}

/// The error of a failed check: the first error of the validator's explanation (counted: it walks the
/// schema). A missing field is reported at the field, an unknown one at its own path, the value itself
/// at `/`.
fn failed_check(
    validator: &Rc<Validator>,
    value: &dpi_schema::Value,
    reason: CheckReason,
    context: &Context,
) -> ChordError {
    crate::metrics::count_walk(context, 1);
    // A value that failed the check has at least one error.
    let errors = validator.errors(value);
    let error = errors.first();
    let path = error
        .map(|error| {
            if error.path.is_empty() {
                "/"
            } else {
                error.path.as_str()
            }
        })
        .unwrap_or("/");
    let message = error
        .map(|error| error.message.as_str())
        .unwrap_or("invalid");
    let prefix = if path == "/" {
        reason.as_str().to_string()
    } else {
        format!("{}{path}", reason.as_str())
    };
    ChordError::invalid(
        reason.invalid_reason(),
        format!("{prefix}: {message}"),
        Some(dpi_schema::Value::object([(
            Rc::from("path"),
            dpi_schema::Value::string(path),
        )])),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::background_context;
    use crate::contracts::schema::{obj, str};
    use dpi_schema::Value;

    fn owners() -> JsonSchema {
        // A closed object with one required string field: what a contract's params compile to.
        JsonSchema::from_value(obj([("name", str())]).value())
    }

    #[test]
    fn a_valid_value_passes() {
        let validator = ValidatorCache::new();
        let compiled = validator.get(&owners(), &background_context());
        let value = Value::object([("name", Value::string("x"))]);
        assert!(check(&compiled, &value, CheckReason::Args, &background_context()).is_ok());
    }

    #[test]
    fn a_failed_check_names_the_path_and_the_reason() {
        let validator = ValidatorCache::new();
        let compiled = validator.get(&owners(), &background_context());
        let missing = Value::object(Vec::<(Rc<str>, Value)>::new());
        let error = check(
            &compiled,
            &missing,
            CheckReason::Args,
            &background_context(),
        )
        .unwrap_err();
        assert_eq!(error.code(), "invalid");
        assert_eq!(error.reason(), Some("args"));
        assert!(
            error.message().starts_with("args/name: "),
            "{}",
            error.message()
        );
        let extra = Value::object([("name", Value::string("x")), ("other", Value::number(1.0))]);
        let error = check(&compiled, &extra, CheckReason::Args, &background_context()).unwrap_err();
        assert!(error.message().contains("other"), "{}", error.message());
    }

    #[test]
    fn a_validator_compiles_once() {
        let validator = ValidatorCache::new();
        assert!(!validator.is_compiled());
        let first = validator.get(&owners(), &background_context());
        assert!(validator.is_compiled());
        let second = validator.get(&owners(), &background_context());
        assert!(Rc::ptr_eq(&first, &second));
    }
}
