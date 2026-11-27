// Coercion: three passes that turn a loosely typed value into the value a schema most likely meant.
//
// Only a validator compiled with coercion has it, and it is built on the first `coerce()` or `parse()`; the
// check path never runs it. The three passes, in order:
//
//   1. Optional nulls: a `null` in an optional property whose schema rejects null is dropped.
//   2. Conversions, ported from TypeBox 1.3.27's `Value.Convert` (MIT): `null` becomes `"null"` for a
//      string, `"3.5"` becomes 3 for an integer, a single value becomes a one-item array, and a union
//      takes the first branch whose conversion the whole schema accepts.
//   3. Primitive coercion by `type`, as Ajv's `coerceTypes`, for what pass 2 leaves - a type array such as
//      `["integer", "null"]`, or `""` for `null`.
//
// Where the passes disagree, pass 2 wins: `null` for a required string becomes `"null"`, not `""`. Every
// pass is copy-on-write: an object or an array is copied only when a member changes, so an unchanged value
// comes back as the same `Rc` and the input is never modified.

use std::rc::Rc;

use crate::bigint::BigInt;
use crate::compiler::Compiler;
use crate::jsnum;
use crate::json::bigint_value;
use crate::regex::Regex;
use crate::resolver::as_object;
use crate::schema::JsonSchema;
use crate::value::{Object, Value, is_integer};

/// Coerces values for one compiled schema.
///
/// The original's `Coercer` holds the `Compiler` itself; here it holds an `Rc` of it, which is the same
/// lifetime with a reference count: the validator and its coercer share one compiler.
pub struct Coercer {
    compiler: Rc<Compiler>,
    root: JsonSchema,
    /// The (schema, value) pairs being converted, as a stack of identity keys.
    entered: Vec<(usize, u64)>,
    /// How often a re-entry was cut short; results computed across one are not memoized.
    cuts: u32,
    /// `$ref` results by (target, value) within one call.
    memo: Vec<((usize, u64), Value)>,
}

impl Coercer {
    /// A coercer for `root`, compiled by `compiler`.
    pub fn new(compiler: Rc<Compiler>, root: JsonSchema) -> Coercer {
        Coercer {
            compiler,
            root,
            entered: Vec::new(),
            cuts: 0,
            memo: Vec::new(),
        }
    }

    /// Whether `value` passes the schema `node`; `None` when the node cannot be compiled.
    fn passes(&self, node: &JsonSchema, base: &str, value: &Value) -> Option<bool> {
        match self.compiler.check(node, base) {
            Ok(check) => Some(check(value)),
            Err(_) => None,
        }
    }

    fn base_of(&self, node: &JsonSchema, base: &str) -> String {
        self.compiler.resolver.base_for(node, base)
    }

    /// `value` coerced: a copy along the changed paths only, or `value` itself when nothing changes.
    pub fn coerce(&mut self, value: &Value) -> Value {
        let base = crate::resolver::DEFAULT_BASE.to_string();
        let without_nulls = self.drop_optional_nulls(value, &self.root.clone(), &base);
        let converted = self.convert_only(&without_nulls);
        self.coerce_types(&converted, &self.root.clone(), &base)
    }

    /// Pass 2 alone, as TypeBox's `Value.Convert`.
    pub fn convert_only(&mut self, value: &Value) -> Value {
        self.memo.clear();
        self.cuts = 0;
        let root = self.root.clone();
        self.convert(&root, crate::resolver::DEFAULT_BASE, value)
    }

    // ---------------------------------------------------------------------------------------------
    // Pass 1: optional nulls
    // ---------------------------------------------------------------------------------------------

    fn drop_optional_nulls(&mut self, value: &Value, schema: &JsonSchema, base: &str) -> Value {
        if !matches!(schema, JsonSchema::Object(_)) {
            return value.clone();
        }
        let base = self.base_of(schema, base);
        if let Value::Array(items) = value {
            let mut out: Option<Vec<Value>> = None;
            for (index, item) in items.iter().enumerate() {
                let item_schema = item_schema_at(schema, index);
                let next = match item_schema {
                    Some(item_schema) => self.drop_optional_nulls(item, &item_schema, &base),
                    None => item.clone(),
                };
                if !same(&next, item) {
                    out.get_or_insert_with(|| items.to_vec())[index] = next;
                }
            }
            return match out {
                Some(items) => Value::Array(Rc::new(items)),
                None => value.clone(),
            };
        }
        if !value.is_object() {
            return value.clone();
        }
        let properties = schema.get("properties").and_then(as_object);
        let patterns: Vec<(Rc<Regex>, Value)> =
            match schema.get("patternProperties").and_then(as_object) {
                Some(patterns) => patterns
                    .iter()
                    .map(|(key, value)| (crate::compiler::pattern(key), value.clone()))
                    .collect(),
                None => Vec::new(),
            };
        let additional = schema
            .get("additionalProperties")
            .filter(|extra| matches!(extra, Value::Object(_)))
            .cloned();
        if patterns.is_empty() && additional.is_none() && properties.is_none() {
            return value.clone();
        }
        let required: Vec<&str> = match schema.get("required") {
            Some(Value::Array(items)) => items.iter().filter_map(Value::as_str_value).collect(),
            _ => Vec::new(),
        };
        let mut out: Option<Object> = None;
        if let Some(properties) = properties {
            for (key, property) in properties.iter() {
                if value.get(key).is_none() {
                    continue;
                }
                let property_schema = JsonSchema::from(property);
                let is_ref = property_schema.has("$ref");
                let item = value.get(key).expect("present");
                if matches!(item, Value::Null)
                    && !required.contains(&&**key)
                    && !is_ref
                    && self.passes(&property_schema, &base, &Value::Null) == Some(false)
                {
                    out.get_or_insert_with(|| Object::from(value)).remove(key);
                    continue;
                }
                let next = self.drop_optional_nulls(item, &property_schema, &base);
                if !same(&next, item) {
                    out.get_or_insert_with(|| Object::from(value))
                        .insert(Rc::clone(key), next);
                }
            }
        }
        // Values of pattern and additional properties are walked for their own optional nulls; the keys
        // themselves are not optional properties, so they stay.
        if !patterns.is_empty() || additional.is_some() {
            for (key, item) in value.properties() {
                let mut matched = properties.is_some_and(|properties| properties.has(key));
                for (pattern, pattern_schema) in &patterns {
                    if !pattern.test(key) {
                        continue;
                    }
                    matched = true;
                    let current = out
                        .as_ref()
                        .and_then(|out| out.get(key))
                        .unwrap_or(item)
                        .clone();
                    let next = self.drop_optional_nulls(
                        &current,
                        &JsonSchema::from(pattern_schema),
                        &base,
                    );
                    if !same(&next, &current) {
                        out.get_or_insert_with(|| Object::from(value))
                            .insert(Rc::clone(key), next);
                    }
                }
                if !matched {
                    if let Some(additional) = &additional {
                        let next =
                            self.drop_optional_nulls(item, &JsonSchema::from(additional), &base);
                        if !same(&next, item) {
                            out.get_or_insert_with(|| Object::from(value))
                                .insert(Rc::clone(key), next);
                        }
                    }
                }
            }
        }
        match out {
            Some(object) => Value::Object(Rc::new(object)),
            None => value.clone(),
        }
    }

    // ---------------------------------------------------------------------------------------------
    // Pass 2: TypeBox's conversion rules
    // ---------------------------------------------------------------------------------------------

    fn convert(&mut self, schema: &JsonSchema, base: &str, value: &Value) -> Value {
        if !matches!(schema, JsonSchema::Object(_)) {
            return value.clone();
        }
        let base = self.base_of(schema, base);
        if let Some(reference) = schema.get("$ref").and_then(Value::as_str_value) {
            let Ok(target) = self.compiler.resolver.resolve(reference, &base) else {
                return value.clone();
            };
            if !matches!(target.node, JsonSchema::Object(_)) {
                return value.clone();
            }
            return self.reenter(&target.node, &target.base, value, true);
        }
        self.convert_keywords(schema, &base, value)
    }

    /// One schema node's conversion: its first keyword among `const`, `enum`, the unions, `allOf` and
    /// `type`.
    fn convert_keywords(&mut self, schema: &JsonSchema, base: &str, value: &Value) -> Value {
        if schema.has("const") {
            let constant = schema.get("const").cloned().unwrap_or(Value::Null);
            return convert_literal(&constant, value);
        }
        if let Some(Value::Array(values)) = schema.get("enum") {
            return self.convert_enum(schema, values, base, value);
        }
        for keyword in ["anyOf", "oneOf"] {
            if let Some(Value::Array(branches)) = schema.get(keyword) {
                return self.convert_union(schema, branches, base, value);
            }
        }
        if let Some(Value::Array(members)) = schema.get("allOf") {
            let mut next = value.clone();
            for member in members.iter() {
                next = self.convert(&JsonSchema::from(member), base, &next);
            }
            return self.convert_members(schema, base, &next);
        }
        // `switch (node.type)` in the original: an absent `type` reaches `case undefined`, which converts
        // members; a `type` that is not a string (a type array) reaches `default` and converts nothing.
        let kind = match schema.get("type") {
            None => None,
            Some(Value::String(name)) => Some(Some(name)),
            Some(_) => return value.clone(),
        };
        match kind.flatten().map(|name| &**name) {
            Some("string") => or_value(try_string(value), value),
            Some("number") => or_value(try_number(value), value),
            Some("integer") => match try_number(value) {
                Some(Value::Number(number)) => Value::Number(number.trunc()),
                _ => value.clone(),
            },
            Some("boolean") => or_value(try_boolean(value), value),
            Some("null") => or_value(try_null(value), value),
            Some("bigint") => or_value(try_bigint(value), value),
            Some("undefined") => try_undefined(value).unwrap_or_else(|| value.clone()),
            Some("array") => self.convert_array(schema, base, value),
            Some("object") => self.convert_object(schema, base, value),
            Some(_) => value.clone(),
            None => {
                if schema.has("properties") || schema.has("patternProperties") {
                    return self.convert_object(schema, base, value);
                }
                if schema.has("items") || schema.has("prefixItems") {
                    return self.convert_array(schema, base, value);
                }
                value.clone()
            }
        }
    }

    /// An enum is a union of its values: a member stays, else the first value the input converts to.
    fn convert_enum(
        &mut self,
        schema: &JsonSchema,
        values: &[Value],
        base: &str,
        value: &Value,
    ) -> Value {
        if values
            .iter()
            .any(|member| crate::value::object_is(member, value))
        {
            return value.clone();
        }
        for member in values {
            let candidate = convert_literal(member, value);
            if !crate::value::object_is(&candidate, value)
                && self.passes(schema, base, &candidate) == Some(true)
            {
                return candidate;
            }
        }
        value.clone()
    }

    /// A value one branch accepts stays; else the first branch's conversion that the whole union accepts.
    fn convert_union(
        &mut self,
        schema: &JsonSchema,
        branches: &[Value],
        base: &str,
        value: &Value,
    ) -> Value {
        let accepted = branches
            .iter()
            .any(|branch| self.passes(&JsonSchema::from(branch), base, value) == Some(true));
        if accepted {
            return self.convert_members(schema, base, value);
        }
        for branch in branches {
            let converted = self.convert(&JsonSchema::from(branch), base, value);
            let candidate = self.convert_members(schema, base, &converted);
            if self.passes(schema, base, &candidate) == Some(true) {
                return candidate;
            }
        }
        self.convert_members(schema, base, value)
    }

    /// The object members of a union or intersection node, when it declares any.
    fn convert_members(&mut self, schema: &JsonSchema, base: &str, value: &Value) -> Value {
        let declares = schema.has("properties")
            || schema.has("patternProperties")
            || schema.has("additionalProperties");
        if declares {
            self.convert_object(schema, base, value)
        } else {
            value.clone()
        }
    }

    fn convert_array(&mut self, schema: &JsonSchema, base: &str, value: &Value) -> Value {
        let prefix: Option<Vec<Value>> = match (schema.get("items"), schema.get("prefixItems")) {
            (Some(Value::Array(items)), _) => Some(items.as_slice().to_vec()),
            (_, Some(Value::Array(items))) => Some(items.as_slice().to_vec()),
            _ => None,
        };
        if let Some(prefix) = prefix {
            // A tuple converts its items and never wraps a single value.
            let Value::Array(items) = value else {
                return value.clone();
            };
            let rest = match schema.get("items") {
                Some(Value::Array(_)) => None,
                other => other.cloned(),
            };
            let mut out: Option<Vec<Value>> = None;
            for (index, item) in items.iter().enumerate() {
                let item_schema = match prefix.get(index) {
                    Some(schema) => Some(schema.clone()),
                    None => rest.clone(),
                };
                let Some(item_schema) = item_schema else {
                    continue;
                };
                let next = self.convert(&JsonSchema::from(&item_schema), base, item);
                if !same(&next, item) {
                    out.get_or_insert_with(|| items.to_vec())[index] = next;
                }
            }
            return match out {
                Some(items) => Value::Array(Rc::new(items)),
                None => value.clone(),
            };
        }
        if let Value::Array(items) = value {
            let Some(item) = schema.get("items") else {
                return value.clone();
            };
            let item = JsonSchema::from(item);
            let mut out: Option<Vec<Value>> = None;
            for (index, value) in items.iter().enumerate() {
                let next = self.convert(&item, base, value);
                if !same(&next, value) {
                    out.get_or_insert_with(|| items.to_vec())[index] = next;
                }
            }
            return match out {
                Some(items) => Value::Array(Rc::new(items)),
                None => value.clone(),
            };
        }
        // The wrapped single value is converted by the item schema with the same value: a re-entry point.
        let wrapped = match schema.get("items") {
            Some(item) if matches!(item, Value::Object(_)) => {
                let item_schema = JsonSchema::from(item);
                self.reenter(&item_schema, base, value, false)
            }
            _ => value.clone(),
        };
        Value::array([wrapped])
    }

    fn convert_object(&mut self, schema: &JsonSchema, base: &str, value: &Value) -> Value {
        if !value.is_object() {
            return value.clone();
        }
        let properties = schema.get("properties").and_then(as_object);
        let patterns: Vec<(Rc<Regex>, Value)> =
            match schema.get("patternProperties").and_then(as_object) {
                Some(patterns) => patterns
                    .iter()
                    .map(|(key, value)| (crate::compiler::pattern(key), value.clone()))
                    .collect(),
                None => Vec::new(),
            };
        let additional = schema
            .get("additionalProperties")
            .filter(|extra| matches!(extra, Value::Object(_)))
            .cloned();
        let mut out: Option<Object> = None;
        for (key, item) in value.properties() {
            // An `undefined` property counts as absent.
            if matches!(item, Value::Undefined) {
                continue;
            }
            let mut next = item.clone();
            let mut matched = properties.is_some_and(|properties| properties.has(key));
            if let Some(property) = properties.and_then(|properties| properties.get(key)) {
                next = self.convert(&JsonSchema::from(property), base, &next);
            }
            for (pattern, pattern_schema) in &patterns {
                if pattern.test(key) {
                    matched = true;
                    next = self.convert(&JsonSchema::from(pattern_schema), base, &next);
                }
            }
            if !matched {
                if let Some(additional) = &additional {
                    next = self.convert(&JsonSchema::from(additional), base, &next);
                }
            }
            if !same(&next, item) {
                out.get_or_insert_with(|| Object::from(value))
                    .insert(Rc::clone(key), next);
            }
        }
        match out {
            Some(object) => Value::Object(Rc::new(object)),
            None => value.clone(),
        }
    }

    /// `node` converted for `value` at a re-entry point: unchanged when that pair is already being converted.
    fn reenter(&mut self, node: &JsonSchema, base: &str, value: &Value, memoize: bool) -> Value {
        let key = (schema_key(node), value_key(value));
        if self.entered.contains(&key) {
            self.cuts += 1;
            return value.clone();
        }
        if memoize {
            if let Some((_, result)) = self.memo.iter().find(|(entry, _)| *entry == key) {
                return result.clone();
            }
        }
        let cuts = self.cuts;
        self.entered.push(key);
        let result = self.convert(node, base, value);
        self.entered.pop();
        if memoize && self.cuts == cuts {
            self.memo.push((key, result.clone()));
        }
        result
    }

    // ---------------------------------------------------------------------------------------------
    // Pass 3: primitive coercion by type
    // ---------------------------------------------------------------------------------------------

    fn coerce_types(&mut self, value: &Value, schema: &JsonSchema, base: &str) -> Value {
        if !matches!(schema, JsonSchema::Object(_)) {
            return value.clone();
        }
        let base = self.base_of(schema, base);
        let mut next = value.clone();
        if let Some(Value::Array(members)) = schema.get("allOf") {
            for member in members.iter() {
                next = self.coerce_types(&next, &JsonSchema::from(member), &base);
            }
        }
        for keyword in ["anyOf", "oneOf"] {
            if let Some(Value::Array(branches)) = schema.get(keyword) {
                next = self.coerce_union(&next, branches, &base);
            }
        }
        let types = types_of(schema);
        let matches_member = types.len() > 1 && types.iter().any(|name| matches_type(&next, name));
        if !types.is_empty() && !matches_member {
            for name in &types {
                let candidate = coerce_primitive(&next, name);
                if !same(&candidate, &next) {
                    next = candidate;
                    break;
                }
            }
        }
        if types.contains(&"object") && next.is_object() {
            next = self.coerce_properties(&next, schema, &base);
        }
        if types.contains(&"array") {
            if let Value::Array(items) = &next {
                let mut out: Option<Vec<Value>> = None;
                for (index, item) in items.iter().enumerate() {
                    let item_schema = item_schema_at(schema, index);
                    let coerced = match item_schema {
                        Some(item_schema) => self.coerce_types(item, &item_schema, &base),
                        None => item.clone(),
                    };
                    if !same(&coerced, item) {
                        out.get_or_insert_with(|| items.to_vec())[index] = coerced;
                    }
                }
                if let Some(items) = out {
                    next = Value::Array(Rc::new(items));
                }
            }
        }
        next
    }

    fn coerce_union(&mut self, value: &Value, branches: &[Value], base: &str) -> Value {
        for branch in branches {
            if self.passes(&JsonSchema::from(branch), base, value) == Some(true) {
                return value.clone();
            }
        }
        for branch in branches {
            let coerced = self.coerce_types(value, &JsonSchema::from(branch), base);
            if self.passes(&JsonSchema::from(branch), base, &coerced) == Some(true) {
                return coerced;
            }
        }
        value.clone()
    }

    fn coerce_properties(&mut self, value: &Value, schema: &JsonSchema, base: &str) -> Value {
        let properties = schema.get("properties").and_then(as_object);
        let patterns: Vec<(Rc<Regex>, Value)> =
            match schema.get("patternProperties").and_then(as_object) {
                Some(patterns) => patterns
                    .iter()
                    .map(|(key, value)| (crate::compiler::pattern(key), value.clone()))
                    .collect(),
                None => Vec::new(),
            };
        let additional = schema
            .get("additionalProperties")
            .filter(|extra| matches!(extra, Value::Object(_)))
            .cloned();
        let mut out: Option<Object> = None;
        if let Some(properties) = properties {
            for (key, property) in properties.iter() {
                let Some(item) = value.get(key) else {
                    continue;
                };
                let next = self.coerce_types(item, &JsonSchema::from(property), base);
                if !same(&next, item) {
                    out.get_or_insert_with(|| Object::from(value))
                        .insert(Rc::clone(key), next);
                }
            }
        }
        for (key, item) in value.properties() {
            let mut matched = properties.is_some_and(|properties| properties.has(key));
            let mut next = out
                .as_ref()
                .and_then(|out| out.get(key))
                .cloned()
                .unwrap_or_else(|| item.clone());
            let before = next.clone();
            for (pattern, pattern_schema) in &patterns {
                if !pattern.test(key) {
                    continue;
                }
                matched = true;
                next = self.coerce_types(&next, &JsonSchema::from(pattern_schema), base);
            }
            if !matched {
                if let Some(additional) = &additional {
                    next = self.coerce_types(&next, &JsonSchema::from(additional), base);
                }
            }
            if !same(&next, &before) {
                out.get_or_insert_with(|| Object::from(value))
                    .insert(Rc::clone(key), next);
            }
        }
        match out {
            Some(object) => Value::Object(Rc::new(object)),
            None => value.clone(),
        }
    }
}

/// The schema of an array's item at `index`: a tuple's for its prefix, `items` after `prefixItems`, or
/// `items` for every item. `None` when nothing applies.
fn item_schema_at(schema: &JsonSchema, index: usize) -> Option<JsonSchema> {
    if let Some(Value::Array(items)) = schema.get("items") {
        return items.get(index).map(JsonSchema::from);
    }
    if let Some(Value::Array(prefix)) = schema.get("prefixItems") {
        if index < prefix.len() {
            return Some(JsonSchema::from(&prefix[index]));
        }
    }
    schema.get("items").map(JsonSchema::from)
}

/// Whether two values are the same by identity (or, for a scalar, the same value).
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => Rc::ptr_eq(x, y),
        (Value::Array(x), Value::Array(y)) => Rc::ptr_eq(x, y),
        (Value::String(x), Value::String(y)) => Rc::ptr_eq(x, y),
        (Value::Bytes(x), Value::Bytes(y)) => Rc::ptr_eq(x, y),
        (Value::BigInt(x), Value::BigInt(y)) => Rc::ptr_eq(x, y),
        (Value::Number(x), Value::Number(y)) => x.to_bits() == y.to_bits(),
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Null, Value::Null) | (Value::Undefined, Value::Undefined) => true,
        _ => false,
    }
}

fn or_value(result: Option<Value>, value: &Value) -> Value {
    result.unwrap_or_else(|| value.clone())
}

/// A literal (`const`, an enum value) taken from a value of another type that converts to exactly it.
fn convert_literal(literal: &Value, value: &Value) -> Value {
    if crate::value::object_is(literal, value) {
        return value.clone();
    }
    let result = match literal {
        Value::String(_) => try_string(value),
        Value::Number(_) => try_number(value),
        Value::Bool(_) => try_boolean(value),
        Value::BigInt(_) => try_bigint(value),
        _ => None,
    };
    match result {
        Some(converted) if crate::value::object_is(&converted, literal) => converted,
        _ => value.clone(),
    }
}

fn try_string(value: &Value) -> Option<Value> {
    match value {
        Value::BigInt(_) | Value::Bool(_) => Some(Value::string(jsnum::value_to_string(value))),
        Value::Number(number) if number.is_finite() => {
            Some(Value::string(jsnum::number_to_string(*number)))
        }
        Value::Null => Some(Value::string("null")),
        Value::String(_) => Some(value.clone()),
        Value::Undefined => Some(Value::string("")),
        _ => None,
    }
}

fn try_number(value: &Value) -> Option<Value> {
    match value {
        Value::BigInt(bigint) => {
            // Only a bigint a double can hold exactly.
            let number = bigint.to_f64();
            match BigInt::from_f64(number) {
                Some(back) if back == **bigint => Some(Value::Number(number)),
                _ => None,
            }
        }
        Value::Bool(flag) => Some(Value::Number(if *flag { 1.0 } else { 0.0 })),
        Value::Number(number) if number.is_finite() => Some(value.clone()),
        Value::Null | Value::Undefined => Some(Value::Number(0.0)),
        Value::String(text) => {
            let text: &str = text;
            let number = jsnum::to_number(text);
            if number.is_finite() {
                return Some(Value::Number(number));
            }
            let lowercase = text.to_lowercase();
            if lowercase == "false" {
                return Some(Value::Number(0.0));
            }
            if lowercase == "true" {
                return Some(Value::Number(1.0));
            }
            match big_int_of_string(text) {
                Some(bigint) => {
                    let number = bigint.to_f64();
                    if number.is_finite() && number.abs() <= 9007199254740991.0 {
                        Some(Value::Number(number))
                    } else {
                        None
                    }
                }
                None => None,
            }
        }
        _ => None,
    }
}

/// TypeBox's `TryBigInt` of a string: `12n`, `12.5` (truncated) or `12`.
fn big_int_of_string(text: &str) -> Option<BigInt> {
    if let Some(body) = text.strip_suffix('n') {
        return BigInt::parse(body);
    }
    if let Some((whole, _)) = text.split_once('.') {
        return BigInt::parse(whole);
    }
    BigInt::parse(text)
}

fn try_bigint(value: &Value) -> Option<Value> {
    match value {
        Value::BigInt(_) => Some(value.clone()),
        Value::Bool(flag) => Some(bigint_value(if *flag {
            BigInt::parse("1").expect("one")
        } else {
            BigInt::zero()
        })),
        Value::Number(number) if number.is_finite() => {
            BigInt::from_f64(number.trunc()).map(bigint_value)
        }
        Value::Null | Value::Undefined => Some(bigint_value(BigInt::zero())),
        Value::String(text) => {
            let text: &str = text;
            if let Some(bigint) = big_int_of_string(text) {
                return Some(bigint_value(bigint));
            }
            let lowercase = text.to_lowercase();
            if lowercase == "false" {
                Some(bigint_value(BigInt::zero()))
            } else if lowercase == "true" {
                Some(bigint_value(BigInt::parse("1").expect("one")))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn try_undefined(value: &Value) -> Option<Value> {
    match value {
        Value::Undefined | Value::Null => Some(Value::Undefined),
        Value::Bool(false) => Some(Value::Undefined),
        Value::Number(number) if *number == 0.0 => Some(Value::Undefined),
        Value::BigInt(bigint) if bigint.is_zero() => Some(Value::Undefined),
        Value::String(text) => {
            let text: &str = text;
            let lowercase = text.to_lowercase();
            (lowercase == "undefined" || lowercase == "null" || text.is_empty() || text == "0")
                .then_some(Value::Undefined)
        }
        _ => None,
    }
}

fn try_boolean(value: &Value) -> Option<Value> {
    match value {
        Value::Bool(_) => Some(value.clone()),
        Value::BigInt(bigint) => match bigint.to_string().as_str() {
            "0" => Some(Value::Bool(false)),
            "1" => Some(Value::Bool(true)),
            _ => None,
        },
        Value::Number(number) if number.is_finite() => {
            if *number == 0.0 {
                Some(Value::Bool(false))
            } else if *number == 1.0 {
                Some(Value::Bool(true))
            } else {
                None
            }
        }
        Value::Null | Value::Undefined => Some(Value::Bool(false)),
        Value::String(text) => {
            let text: &str = text;
            let lowercase = text.to_lowercase();
            if lowercase == "false" || text == "0" {
                Some(Value::Bool(false))
            } else if lowercase == "true" || text == "1" {
                Some(Value::Bool(true))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn try_null(value: &Value) -> Option<Value> {
    match value {
        Value::Null => Some(Value::Null),
        Value::Undefined => Some(Value::Null),
        Value::Bool(false) => Some(Value::Null),
        Value::Number(number) if *number == 0.0 => Some(Value::Null),
        Value::BigInt(bigint) if bigint.is_zero() => Some(Value::Null),
        Value::String(text) => {
            let text: &str = text;
            let lowercase = text.to_lowercase();
            (lowercase == "undefined" || lowercase == "null" || text.is_empty() || text == "0")
                .then_some(Value::Null)
        }
        _ => None,
    }
}

/// The `type` names of a schema, which may be a list.
fn types_of(schema: &JsonSchema) -> Vec<&str> {
    match schema.get("type") {
        Some(Value::String(name)) => vec![name],
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str_value).collect(),
        _ => Vec::new(),
    }
}

fn matches_type(value: &Value, name: &str) -> bool {
    match name {
        "number" => matches!(value, Value::Number(number) if number.is_finite()),
        "integer" => matches!(value, Value::Number(number) if is_integer(*number)),
        "boolean" => matches!(value, Value::Bool(_)),
        "string" => matches!(value, Value::String(_)),
        "null" => matches!(value, Value::Null),
        "bigint" => matches!(value, Value::BigInt(_)),
        "undefined" => matches!(value, Value::Undefined),
        "array" => matches!(value, Value::Array(_)),
        "object" => value.is_object(),
        _ => false,
    }
}

fn coerce_primitive(value: &Value, name: &str) -> Value {
    match name {
        "number" | "integer" => match value {
            Value::Null => Value::Number(0.0),
            Value::String(text) if !text.trim().is_empty() => {
                let text: &str = text;
                let parsed = jsnum::to_number(text);
                let ok = if name == "number" {
                    parsed.is_finite()
                } else {
                    is_integer(parsed)
                };
                if ok {
                    Value::Number(parsed)
                } else {
                    value.clone()
                }
            }
            Value::Bool(flag) => Value::Number(if *flag { 1.0 } else { 0.0 }),
            _ => value.clone(),
        },
        "boolean" => match value {
            Value::Null => Value::Bool(false),
            Value::String(text) if &**text == "true" => Value::Bool(true),
            Value::String(text) if &**text == "false" => Value::Bool(false),
            Value::Number(number) if *number == 1.0 => Value::Bool(true),
            Value::Number(number) if *number == 0.0 => Value::Bool(false),
            _ => value.clone(),
        },
        "string" => match value {
            Value::Null => Value::string(""),
            Value::Number(number) => Value::string(jsnum::number_to_string(*number)),
            Value::Bool(flag) => Value::string(if *flag { "true" } else { "false" }),
            _ => value.clone(),
        },
        "null" => match value {
            Value::String(text) if text.is_empty() => Value::Null,
            Value::Number(number) if *number == 0.0 => Value::Null,
            Value::Bool(false) => Value::Null,
            _ => value.clone(),
        },
        _ => value.clone(),
    }
}

/// A value's identity for the re-entry guard and the memo: `Object.is` semantics, so `-0` and `0` differ
/// and a scalar is its own key.
fn value_key(value: &Value) -> u64 {
    match value {
        Value::Object(object) => Rc::as_ptr(object) as u64,
        Value::Array(items) => Rc::as_ptr(items) as u64,
        Value::String(text) => Rc::as_ptr(text) as *const u8 as u64,
        Value::Bytes(bytes) => Rc::as_ptr(bytes) as u64,
        Value::BigInt(bigint) => Rc::as_ptr(bigint) as u64,
        Value::Null => 0x7ff8_0000_0000_0001,
        Value::Undefined => 0x7ff8_0000_0000_0002,
        Value::Bool(flag) => 0x7ff8_0000_0000_0000 | (u64::from(*flag) + 3),
        Value::Number(number) => number.to_bits(),
    }
}

fn schema_key(schema: &JsonSchema) -> usize {
    match schema {
        JsonSchema::Object(object) => Rc::as_ptr(object) as usize,
        JsonSchema::True => usize::MAX,
        JsonSchema::False => usize::MAX - 1,
        JsonSchema::NotASchema(_) => usize::MAX - 2,
    }
}

impl From<&Value> for Object {
    fn from(value: &Value) -> Object {
        match value {
            Value::Object(object) => (**object).clone(),
            _ => Object::default(),
        }
    }
}
