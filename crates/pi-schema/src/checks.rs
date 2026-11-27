// Check factories: each returns a closure that captures only its arguments, never the compiler.
//
// The original writes these as JavaScript closures and adds one optimization on top: a *leaf* check
// (a type, a `const`, an `enum`, a bound, a pattern) is registered with a numeric code and its
// argument, so the object and array loops run it inline in a `switch` instead of calling through a
// function pointer. That matters in V8, where a call through a list is not inlined. In Rust a closure
// call is already a direct call the optimizer can inline, so the leaf codes are kept only where they
// still pay: the object loops use them to classify a property's check once, so the hot path is a
// `match` on a small enum rather than an indirect call per property.

use std::rc::Rc;

use crate::jsnum::NumberValue;
use crate::regex::Regex;
use crate::value::{Value, is_integer, type_bit};

pub use crate::jsnum::{code_points, is_multiple};
pub use crate::value::deep_equal;

/// A compiled boolean check.
pub type Check = Rc<dyn Fn(&Value) -> bool>;

/// A check that always passes.
pub fn always() -> Check {
    Rc::new(|_| true)
}

/// A check that never passes.
pub fn never() -> Check {
    Rc::new(|_| false)
}

/// The check of a `type` name, or `never` for an unknown one.
///
/// `bytes` (a `Uint8Array`), `bigint` (TypeBox's `Type.BigInt`) and `undefined` (TypeBox's
/// `Type.Undefined`) extend JSON Schema for values that never pass through JSON. A `number` must be
/// finite, as in TypeBox: JSON has no NaN or Infinity, so only a value built in code can be one.
pub fn type_check(name: &str) -> Check {
    let name = name.to_string();
    match name.as_str() {
        "string" => Rc::new(|value| matches!(value, Value::String(_))),
        "number" => Rc::new(|value| matches!(value, Value::Number(number) if number.is_finite())),
        "integer" => Rc::new(|value| matches!(value, Value::Number(number) if is_integer(*number))),
        "boolean" => Rc::new(|value| matches!(value, Value::Bool(_))),
        "null" => Rc::new(|value| matches!(value, Value::Null)),
        "array" => Rc::new(|value| matches!(value, Value::Array(_))),
        "object" => Rc::new(|value| value.is_object()),
        "bytes" => Rc::new(|value| matches!(value, Value::Bytes(_))),
        "bigint" => Rc::new(|value| matches!(value, Value::BigInt(_))),
        "undefined" => Rc::new(|value| matches!(value, Value::Undefined)),
        _ => never(),
    }
}

/// Any of the named types, by one mask test.
pub fn type_list_check(names: &[&str]) -> Check {
    if names.len() == 1 {
        return type_check(names[0]);
    }
    let mask = names.iter().fold(0u16, |mask, name| mask | type_bit(name));
    Rc::new(move |value| value.type_bits() & mask != 0)
}

/// The mask of the named types; an unknown name adds none.
pub fn type_mask(names: &[&str]) -> u16 {
    names.iter().fold(0u16, |mask, name| mask | type_bit(name))
}

/// A mask check, kept for the `anyOf` specialization.
pub fn mask_check(mask: u16) -> Check {
    Rc::new(move |value| value.type_bits() & mask != 0)
}

/// All of `parts`.
pub fn and(parts: Vec<Check>) -> Check {
    match parts.len() {
        0 => always(),
        1 => parts.into_iter().next().expect("one part"),
        _ => Rc::new(move |value| parts.iter().all(|part| part(value))),
    }
}

/// `check` with `uri` pushed onto the dynamic scope while it runs (only for schemas with `$dynamicRef`).
pub fn scoped_check(
    scope: Rc<std::cell::RefCell<Vec<String>>>,
    uri: String,
    check: Check,
) -> Check {
    Rc::new(move |value| {
        // The borrow must end before `check` runs: a nested scope pushes onto the same vector, and a
        // live borrow across it would panic.
        {
            scope.borrow_mut().push(uri.clone());
        }
        let ok = check(value);
        scope.borrow_mut().pop();
        ok
    })
}

/// A check whose implementation is set later: the indirection a recursive reference goes through.
pub struct Slot {
    check: std::cell::RefCell<Option<Check>>,
}

impl Slot {
    /// An empty slot.
    pub fn new() -> Rc<Slot> {
        Rc::new(Slot {
            check: std::cell::RefCell::new(None),
        })
    }

    /// Fills the slot.
    pub fn set(&self, check: Check) {
        *self.check.borrow_mut() = Some(check);
    }

    /// The check that reads the slot.
    pub fn check(slot: &Rc<Slot>) -> Check {
        let slot = Rc::clone(slot);
        Rc::new(move |value| {
            // The borrow is released before the inner check runs: a recursive schema re-enters this slot.
            let check = slot.check.borrow().clone();
            match check {
                Some(check) => check(value),
                // A slot is filled before its check is ever called; a self-reference reached before
                // then would be a compiler bug, and rejecting the value is the safe answer.
                None => false,
            }
        })
    }
}

/// A string's length bounds, pattern and format.
pub fn string_check(
    strict: bool,
    min: usize,
    max: Option<usize>,
    pattern: Option<Rc<Regex>>,
    format: Option<fn(&str) -> bool>,
) -> Check {
    Rc::new(move |value| {
        let Value::String(text) = value else {
            return !strict;
        };
        let length = code_points(text);
        if length < min || max.is_some_and(|max| length > max) {
            return false;
        }
        if let Some(pattern) = &pattern {
            if !pattern.test(text) {
                return false;
            }
        }
        if let Some(format) = format {
            if !format(text) {
                return false;
            }
        }
        true
    })
}

/// The number keywords, for numbers and bigints alike (as TypeBox applies them).
///
/// `mode`: 0 passes other types, 1 requires a number, 2 an integer, 3 a bigint.
pub fn number_check(
    mode: u8,
    min: Option<NumberValue>,
    max: Option<NumberValue>,
    exclusive_min: Option<NumberValue>,
    exclusive_max: Option<NumberValue>,
    multiple_of: Option<NumberValue>,
) -> Check {
    Rc::new(move |value| {
        let subject = match value {
            Value::Number(number) => {
                if mode == 3 || (mode != 0 && !number.is_finite()) {
                    return false;
                }
                if mode == 2 && !is_integer(*number) {
                    return false;
                }
                NumberValue::Number(*number)
            }
            Value::BigInt(bigint) => {
                if mode == 1 || mode == 2 {
                    return false;
                }
                NumberValue::BigInt((**bigint).clone())
            }
            _ => return mode == 0,
        };
        use std::cmp::Ordering;
        if let Some(bound) = &min {
            if matches!(subject.compare(bound), None | Some(Ordering::Less)) {
                return false;
            }
        }
        if let Some(bound) = &max {
            if matches!(subject.compare(bound), None | Some(Ordering::Greater)) {
                return false;
            }
        }
        if let Some(bound) = &exclusive_min {
            if subject.compare(bound) != Some(Ordering::Greater) {
                return false;
            }
        }
        if let Some(bound) = &exclusive_max {
            if subject.compare(bound) != Some(Ordering::Less) {
                return false;
            }
        }
        if let Some(divisor) = &multiple_of {
            if !is_multiple(&subject, divisor) {
                return false;
            }
        }
        true
    })
}

/// A `Uint8Array` within the length bounds.
pub fn bytes_check(min: usize, max: Option<usize>) -> Check {
    Rc::new(move |value| match value {
        Value::Bytes(bytes) => bytes.len() >= min && max.is_none_or(|max| bytes.len() <= max),
        _ => false,
    })
}

/// `inner` for objects; other values pass unless `strict`.
pub fn guard_object(inner: Check, strict: bool) -> Check {
    Rc::new(move |value| {
        if value.is_object() {
            inner(value)
        } else {
            !strict
        }
    })
}

/// `inner` for arrays; other values pass unless `strict`.
pub fn guard_array(inner: Check, strict: bool) -> Check {
    Rc::new(move |value| {
        if matches!(value, Value::Array(_)) {
            inner(value)
        } else {
            !strict
        }
    })
}

/// Whether a combined object or array check also checks the type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Guard {
    /// The caller already checked the type.
    None,
    /// The value must be an object (or array).
    Strict,
    /// Other types pass.
    Loose,
}

/// A declared property of an object check: its name, its check, and how it is matched.
pub struct PropertyEntry {
    /// The property name.
    pub name: Rc<str>,
    /// The check of its value.
    pub check: Check,
    /// Whether the property is required.
    pub required: bool,
}

/// An object with declared properties and no extras.
///
/// A property whose value is `undefined` counts as absent unless it is required; a required property
/// set to `undefined` is present, and its schema decides whether `undefined` is one of its values
/// (TypeBox's `Type.Undefined`, `Unknown`, `Any`).
pub fn declared_object(
    entries: Vec<PropertyEntry>,
    required_count: usize,
    closed: bool,
    guard: Guard,
) -> Check {
    Rc::new(move |value| {
        if !value.is_object() {
            return guard == Guard::Loose;
        }
        let properties = value.properties();
        let mut required = 0;
        for (name, item) in properties {
            let entry = entries.iter().find(|entry| entry.name == *name);
            let Some(entry) = entry else {
                if closed {
                    return false;
                }
                continue;
            };
            if matches!(item, Value::Undefined) && !entry.required {
                continue;
            }
            if !(entry.check)(item) {
                return false;
            }
            if entry.required {
                required += 1;
            }
        }
        required == required_count
    })
}

/// An object with declared properties, required keys that are not declared, pattern properties and
/// additional properties.
pub struct PatternEntry {
    /// The pattern of the property names.
    pub pattern: Rc<Regex>,
    /// The check of their values.
    pub check: Check,
}

pub fn open_object(
    entries: Vec<PropertyEntry>,
    extra_required: Vec<Rc<str>>,
    patterns: Vec<PatternEntry>,
    additional: Option<Check>,
    guard: Guard,
) -> Check {
    // The set of declared names is only worth building when an unmatched key has somewhere to go.
    let known: Option<std::collections::HashSet<Rc<str>>> =
        if !patterns.is_empty() || additional.is_some() {
            Some(entries.iter().map(|entry| Rc::clone(&entry.name)).collect())
        } else {
            None
        };
    Rc::new(move |value| {
        if !value.is_object() {
            return guard == Guard::Loose;
        }
        for entry in &entries {
            let item = value.get(&entry.name);
            // Absent, or an optional property set to `undefined` (which counts as absent).
            let present = match item {
                Some(Value::Undefined) if !entry.required => false,
                Some(_) => true,
                None => false,
            };
            if !present {
                if entry.required {
                    return false;
                }
                continue;
            }
            if !(entry.check)(item.expect("present")) {
                return false;
            }
        }
        for name in &extra_required {
            if !value.get(name).is_some() {
                return false;
            }
        }
        let Some(known) = &known else {
            return true;
        };
        for (name, item) in value.properties() {
            let mut matched = known.contains(name);
            for pattern in &patterns {
                if pattern.pattern.test(name) {
                    matched = true;
                    if !(pattern.check)(item) {
                        return false;
                    }
                }
            }
            if !matched {
                if let Some(additional) = &additional {
                    if !additional(item) {
                        return false;
                    }
                }
            }
        }
        true
    })
}

/// Every property name passes `check` (`value` is an object).
pub fn property_names_check(check: Check) -> Check {
    Rc::new(move |value| {
        value
            .properties()
            .iter()
            .all(|(name, _)| check(&Value::string(&**name)))
    })
}

/// `minProperties` and `maxProperties` (`value` is an object).
pub fn property_count_check(min: usize, max: Option<usize>) -> Check {
    Rc::new(move |value| {
        let count = value.properties().len();
        count >= min && max.is_none_or(|max| count <= max)
    })
}

/// `dependentRequired` (`value` is an object).
pub fn dependent_required_check(entries: Vec<(Rc<str>, Vec<Rc<str>>)>) -> Check {
    Rc::new(move |value| {
        for (key, list) in &entries {
            if value.get(key).is_some() && list.iter().any(|required| value.get(required).is_none())
            {
                return false;
            }
        }
        true
    })
}

/// `dependentSchemas` (`value` is an object).
pub fn dependent_schemas_check(entries: Vec<(Rc<str>, Check)>) -> Check {
    Rc::new(move |value| {
        for (key, check) in &entries {
            if value.get(key).is_some() && !check(value) {
                return false;
            }
        }
        true
    })
}

/// The common array: guard, length bounds, prefix items and the items after them, in one closure.
pub fn list_check(
    guard: Guard,
    min: usize,
    max: Option<usize>,
    prefix: Vec<Check>,
    rest: Option<Check>,
) -> Check {
    Rc::new(move |value| {
        let Value::Array(items) = value else {
            return guard == Guard::Loose;
        };
        if items.len() < min || max.is_some_and(|max| items.len() > max) {
            return false;
        }
        for (index, item) in items.iter().enumerate() {
            let check = match prefix.get(index) {
                Some(check) => check,
                None => match &rest {
                    Some(rest) => rest,
                    None => continue,
                },
            };
            if !check(item) {
                return false;
            }
        }
        true
    })
}

/// Prefix items and the items after them (`value` is an array).
pub fn items_check(prefix: Vec<Check>, rest: Option<Check>) -> Check {
    list_check(Guard::None, 0, None, prefix, rest)
}

/// `minItems` and `maxItems` (`value` is an array).
pub fn length_check(min: usize, max: Option<usize>) -> Check {
    Rc::new(move |value| {
        let length = value.items().len();
        length >= min && max.is_none_or(|max| length <= max)
    })
}

/// `contains` with its bounds (`value` is an array).
pub fn contains_check(check: Check, min: usize, max: Option<usize>) -> Check {
    Rc::new(move |value| {
        let mut count = 0;
        for item in value.items() {
            if check(item) {
                count += 1;
                if max.is_some_and(|max| count > max) {
                    return false;
                }
            }
        }
        count >= min
    })
}

/// `uniqueItems` (`value` is an array).
pub fn unique_check(value: &Value) -> bool {
    let items = value.items();
    for (index, item) in items.iter().enumerate() {
        if items[..index]
            .iter()
            .any(|earlier| deep_equal(earlier, item))
        {
            return false;
        }
    }
    true
}

/// `enum`.
pub fn enum_check(values: Vec<Value>) -> Check {
    Rc::new(move |value| values.iter().any(|member| deep_equal(member, value)))
}

/// `const`.
pub fn const_check(constant: Value) -> Check {
    Rc::new(move |value| deep_equal(&constant, value))
}

/// `anyOf`.
pub fn any_check(checks: Vec<Check>) -> Check {
    Rc::new(move |value| checks.iter().any(|check| check(value)))
}

/// `oneOf`.
pub fn one_check(checks: Vec<Check>) -> Check {
    Rc::new(move |value| checks.iter().filter(|check| check(value)).count() == 1)
}

/// `not`.
pub fn not_check(check: Check) -> Check {
    Rc::new(move |value| !check(value))
}

/// `if`, `then` and `else`.
pub fn if_check(condition: Check, then: Check, otherwise: Check) -> Check {
    Rc::new(move |value| {
        if condition(value) {
            then(value)
        } else {
            otherwise(value)
        }
    })
}

/// A union of objects tagged by a `const` on `key`: the tag selects the one branch that can match.
pub fn tagged_check(key: Rc<str>, tags: Vec<Value>, checks: Vec<Check>) -> Check {
    Rc::new(move |value| {
        if !value.is_object() {
            return false;
        }
        let Some(tag) = value.get(&key) else {
            return false;
        };
        match tags.iter().position(|candidate| deep_equal(candidate, tag)) {
            Some(index) => checks[index](value),
            None => false,
        }
    })
}

/// The `TYPE_*` bits, re-exported so the compiler can name them.
pub use crate::value::{
    TYPE_ARRAY, TYPE_BIGINT, TYPE_BOOLEAN, TYPE_BYTES, TYPE_INTEGER, TYPE_NULL, TYPE_NUMBER,
    TYPE_OBJECT, TYPE_STRING, TYPE_UNDEFINED,
};
