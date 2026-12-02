// Errors of a failed value: a walk over the schema that reports each failing keyword where it fails.
//
// It runs only for a value that already failed the check, and it is built on the first such value and
// kept, so a validator whose values always pass never pays for it. Every message is worded exactly as the
// original words it, because a consumer displays these strings.

use std::collections::HashMap;
use std::rc::Rc;

use crate::ValidationError;
use crate::checks::{code_points, contains_check, enum_check, is_multiple, unique_check};
use crate::compiler::{Compiler, Draft};
use crate::jsnum::NumberValue;
use crate::resolver::{Resolved, as_object};
use crate::schema::JsonSchema;
use crate::value::{Value, is_integer};

/// Explains failures of one compiled schema.
pub struct Explainer {
    compiler: Rc<Compiler>,
    schema: JsonSchema,
    /// The errors of a `$ref` target for one value, within one `errors()` call.
    ///
    /// A recursive union explains every branch to pick the one to blame, and each branch would explain
    /// the same children again, exponentially in the depth. Keyed by target identity and then by value
    /// identity, with the path it was reported at.
    memo: std::cell::RefCell<Memo>,
}

/// Explaining a union walks it once per branch, so a target explained at a path is remembered. Keyed
/// by the target's identity, then by the value's, holding the path and the errors already reported.
type Memo = HashMap<usize, HashMap<usize, (String, Vec<ValidationError>)>>;

impl Explainer {
    /// An explainer for `schema`, compiled by `compiler`.
    pub fn new(compiler: Rc<Compiler>, schema: JsonSchema) -> Explainer {
        Explainer {
            compiler,
            schema,
            memo: std::cell::RefCell::new(HashMap::new()),
        }
    }

    /// Compiles the root check, which the memo's targets must agree with.
    pub fn prepare(&mut self) {
        // Nothing to build: the compiler caches every check as it is first needed.
    }

    /// The errors of `value`, at least one (`value` already failed the check).
    pub fn errors(&mut self, value: &Value) -> Vec<ValidationError> {
        let mut out = Vec::new();
        self.memo.borrow_mut().clear();
        self.walk(
            &self.schema,
            self.compiler.resolver.root_base,
            value,
            "",
            &mut out,
        );
        if out.is_empty() {
            out.push(ValidationError {
                path: String::new(),
                keyword: "schema".to_string(),
                message: "invalid".to_string(),
            });
        }
        out
    }

    fn ok(&self, node: &JsonSchema, base: &str, value: &Value) -> bool {
        match self.compiler.check(node, base) {
            Ok(check) => check(value),
            Err(_) => false,
        }
    }

    // For `$dynamicRef` schemas this walk runs outside the original dynamic scope, so their errors are
    // approximate - which is what the original says of its own explainer too.
    fn walk(
        &self,
        node: &JsonSchema,
        base: &str,
        value: &Value,
        path: &str,
        out: &mut Vec<ValidationError>,
    ) {
        match node {
            JsonSchema::True => return,
            JsonSchema::False => {
                out.push(error(path, "false", "no value is allowed here"));
                return;
            }
            JsonSchema::NotASchema(_) => return,
            JsonSchema::Object(_) => {}
        }
        let base = self.compiler.resolver.base_for(node, base);
        if self.ok(node, &base, value) {
            return;
        }
        let start = out.len();
        let draft = self.compiler.draft;
        if draft == Draft::Seven {
            if let Some(reference) = node.get("$ref").and_then(Value::as_str_value) {
                self.walk_ref(reference, &base, value, path, out);
                return;
            }
        }
        if let Some(kind) = node.get("type") {
            let types: Vec<&str> = match kind {
                Value::String(name) => vec![name],
                Value::Array(items) => items.iter().filter_map(Value::as_str_value).collect(),
                _ => Vec::new(),
            };
            let matches = types.iter().any(|name| self.type_check(name)(value));
            if !matches {
                let names = types.join(" or ");
                out.push(error(
                    path,
                    "type",
                    &format!("expected {names}, got {}", type_name(value)),
                ));
                return;
            }
        }
        if let Some(Value::Array(values)) = node.get("enum") {
            if !enum_check(values.as_slice().to_vec())(value) {
                out.push(error(
                    path,
                    "enum",
                    &format!("expected one of {}", list_values(values)),
                ));
            }
        }
        if node.has("const") {
            let constant = node.get("const").cloned().unwrap_or(Value::Null);
            if !crate::value::deep_equal(&constant, value) {
                out.push(error(
                    path,
                    "const",
                    &format!("expected {}", crate::json::stringify(&constant)),
                ));
            }
        }
        if matches!(value, Value::String(_))
            && node.get("type").and_then(Value::as_str_value) != Some("bytes")
        {
            self.walk_string(node, value, path, out);
        }
        if let (Value::Bytes(bytes), Some("bytes")) =
            (value, node.get("type").and_then(Value::as_str_value))
        {
            self.walk_bytes(node, bytes.len(), path, out);
        }
        if matches!(value, Value::Number(_) | Value::BigInt(_)) {
            self.walk_number(node, value, path, out);
        }
        if value.is_object() {
            self.walk_object(node, &base, value, path, out);
        }
        if matches!(value, Value::Array(_)) {
            self.walk_array(node, &base, value, path, out);
        }
        if let Some(Value::Array(branches)) = node.get("allOf") {
            for branch in branches.iter() {
                self.walk(&JsonSchema::from(branch), &base, value, path, out);
            }
        }
        if let Some(Value::Array(branches)) = node.get("anyOf") {
            self.walk_union(branches, &base, value, path, out, "anyOf");
        }
        if let Some(Value::Array(branches)) = node.get("oneOf") {
            self.walk_union(branches, &base, value, path, out, "oneOf");
        }
        if let Some(not) = node.get("not") {
            if self.ok(&JsonSchema::from(not), &base, value) {
                out.push(error(path, "not", "must not match the schema in not"));
            }
        }
        if let Some(condition) = node.get("if") {
            let branch = if self.ok(&JsonSchema::from(condition), &base, value) {
                node.get("then").map(JsonSchema::from)
            } else {
                node.get("else").map(JsonSchema::from)
            };
            if let Some(branch) = branch {
                self.walk(&branch, &base, value, path, out);
            }
        }
        if let Some(reference) = node.get("$ref").and_then(Value::as_str_value) {
            self.walk_ref(reference, &base, value, path, out);
        }
        if out.len() == start && (node.has("unevaluatedProperties") || node.has("unevaluatedItems"))
        {
            self.walk_unevaluated(node, &base, value, path, out);
        }
        if out.len() == start && node.has("$dynamicRef") {
            out.push(error(
                path,
                "$dynamicRef",
                "does not match the dynamically referenced schema",
            ));
        }
    }

    fn type_check(&self, name: &str) -> crate::checks::Check {
        crate::checks::type_check(name)
    }

    fn walk_ref(
        &self,
        reference: &str,
        base: &str,
        value: &Value,
        path: &str,
        out: &mut Vec<ValidationError>,
    ) {
        let Ok(target) = self.compiler.resolver.resolve(reference, base) else {
            out.push(error(
                path,
                "$ref",
                &format!("unresolved reference {reference}"),
            ));
            return;
        };
        if matches!(target.node, JsonSchema::False)
            && self.compiler.resolver.is_unresolved(reference, base)
        {
            out.push(error(
                path,
                "$ref",
                &format!("unresolved reference {reference}"),
            ));
            return;
        }
        if !matches!(target.node, JsonSchema::Object(_)) || !value.is_object() {
            self.walk(&target.node, &target.base, value, path, out);
            return;
        }
        // The memo is per call: `memo` is cleared in `errors`.
        let key = node_key(&target.node);
        let value_key = value_key(value);
        if let Some((known_path, errors)) = self
            .memo
            .borrow()
            .get(&key)
            .and_then(|values| values.get(&value_key).cloned())
        {
            if known_path == path {
                out.extend(errors);
                return;
            }
        }
        let mut errors = Vec::new();
        self.walk(&target.node, &target.base, value, path, &mut errors);
        self.memo
            .borrow_mut()
            .entry(key)
            .or_default()
            .insert(value_key, (path.to_string(), errors.clone()));
        out.extend(errors);
    }

    fn walk_string(
        &self,
        node: &JsonSchema,
        value: &Value,
        path: &str,
        out: &mut Vec<ValidationError>,
    ) {
        let Value::String(text) = value else {
            return;
        };
        let length = code_points(text);
        if let Some(min) = node.get("minLength").and_then(as_usize) {
            if length < min {
                out.push(error(
                    path,
                    "minLength",
                    &format!("expected at least {min} characters"),
                ));
            }
        }
        if let Some(max) = node.get("maxLength").and_then(as_usize) {
            if length > max {
                out.push(error(
                    path,
                    "maxLength",
                    &format!("expected at most {max} characters"),
                ));
            }
        }
        if let Some(pattern) = node.get("pattern").and_then(Value::as_str_value) {
            let regex = crate::compiler::pattern(pattern);
            if !regex.test(text) {
                out.push(error(
                    path,
                    "pattern",
                    &format!("expected to match {pattern}"),
                ));
            }
        }
        if let Some(name) = node.get("format").and_then(Value::as_str_value) {
            let check = self
                .compiler
                .formats
                .as_ref()
                .and_then(|formats| formats.get(name));
            if let Some(check) = check {
                if !check(text) {
                    out.push(error(path, "format", &format!("expected format {name}")));
                }
            }
        }
    }

    fn walk_bytes(
        &self,
        node: &JsonSchema,
        length: usize,
        path: &str,
        out: &mut Vec<ValidationError>,
    ) {
        if let Some(min) = node.get("minLength").and_then(as_usize) {
            if length < min {
                out.push(error(
                    path,
                    "minLength",
                    &format!("expected at least {min} bytes"),
                ));
            }
        }
        if let Some(max) = node.get("maxLength").and_then(as_usize) {
            if length > max {
                out.push(error(
                    path,
                    "maxLength",
                    &format!("expected at most {max} bytes"),
                ));
            }
        }
    }

    fn walk_number(
        &self,
        node: &JsonSchema,
        value: &Value,
        path: &str,
        out: &mut Vec<ValidationError>,
    ) {
        let subject = match value {
            Value::Number(number) => NumberValue::Number(*number),
            Value::BigInt(bigint) => NumberValue::BigInt((**bigint).clone()),
            _ => return,
        };
        for (keyword, comparison, message) in [
            ("minimum", "minimum", "expected >="),
            ("maximum", "maximum", "expected <="),
            ("exclusiveMinimum", "exclusiveMinimum", "expected >"),
            ("exclusiveMaximum", "exclusiveMaximum", "expected <"),
        ] {
            let Some(bound) = bound_of(node, keyword) else {
                continue;
            };
            let fails = match comparison {
                "minimum" => matches!(
                    subject.compare(&bound),
                    None | Some(std::cmp::Ordering::Less)
                ),
                "maximum" => matches!(
                    subject.compare(&bound),
                    None | Some(std::cmp::Ordering::Greater)
                ),
                "exclusiveMinimum" => subject.compare(&bound) != Some(std::cmp::Ordering::Greater),
                _ => subject.compare(&bound) != Some(std::cmp::Ordering::Less),
            };
            if fails {
                out.push(error(
                    path,
                    keyword,
                    &format!("{message} {}", bound.to_text()),
                ));
            }
        }
        if let Some(divisor) = bound_of(node, "multipleOf") {
            if !is_multiple(&subject, &divisor) {
                out.push(error(
                    path,
                    "multipleOf",
                    &format!("expected a multiple of {}", divisor.to_text()),
                ));
            }
        }
    }

    fn walk_object(
        &self,
        node: &JsonSchema,
        base: &str,
        value: &Value,
        path: &str,
        out: &mut Vec<ValidationError>,
    ) {
        let properties = node.get("properties").and_then(as_object);
        let required: Vec<&str> = match node.get("required") {
            Some(Value::Array(items)) => items.iter().filter_map(Value::as_str_value).collect(),
            _ => Vec::new(),
        };
        for name in &required {
            let present = value.get(name);
            // Present and `undefined`: missing unless its schema takes `undefined`.
            let accepted = match present {
                Some(Value::Undefined) => properties
                    .and_then(|properties| properties.get(name))
                    .is_some_and(|schema| {
                        self.ok(&JsonSchema::from(schema), base, &Value::Undefined)
                    }),
                _ => false,
            };
            let missing = match present {
                None => true,
                Some(Value::Undefined) => !accepted,
                Some(_) => false,
            };
            if missing {
                out.push(error(&pointer(path, name), "required", "missing"));
            }
        }
        if let Some(properties) = properties {
            for (name, schema) in properties.iter() {
                let Some(item) = value.get(name) else {
                    continue;
                };
                if matches!(item, Value::Undefined) {
                    continue;
                }
                self.walk(
                    &JsonSchema::from(schema),
                    base,
                    item,
                    &pointer(path, name),
                    out,
                );
            }
        }
        let patterns: Vec<(Rc<str>, Value)> =
            match node.get("patternProperties").and_then(as_object) {
                Some(patterns) => patterns
                    .iter()
                    .map(|(key, value)| (Rc::clone(key), value.clone()))
                    .collect(),
                None => Vec::new(),
            };
        for (name, item) in value.properties() {
            let mut matched = properties.is_some_and(|properties| properties.has(name));
            for (pattern, schema) in &patterns {
                if crate::compiler::pattern(pattern).test(name) {
                    matched = true;
                    self.walk(
                        &JsonSchema::from(schema),
                        base,
                        item,
                        &pointer(path, name),
                        out,
                    );
                }
            }
            if !matched {
                if let Some(additional) = node.get("additionalProperties") {
                    if additional == &Value::Bool(false) {
                        out.push(error(
                            &pointer(path, name),
                            "additionalProperties",
                            "unknown field",
                        ));
                    } else {
                        self.walk(
                            &JsonSchema::from(additional),
                            base,
                            item,
                            &pointer(path, name),
                            out,
                        );
                    }
                }
            }
            if let Some(names) = node.get("propertyNames") {
                if !self.ok(&JsonSchema::from(names), base, &Value::string(&**name)) {
                    out.push(error(
                        &pointer(path, name),
                        "propertyNames",
                        "invalid property name",
                    ));
                }
            }
        }
        let count = value.properties().len();
        if let Some(min) = node.get("minProperties").and_then(as_usize) {
            if count < min {
                out.push(error(
                    path,
                    "minProperties",
                    &format!("expected at least {min} properties"),
                ));
            }
        }
        if let Some(max) = node.get("maxProperties").and_then(as_usize) {
            if count > max {
                out.push(error(
                    path,
                    "maxProperties",
                    &format!("expected at most {max} properties"),
                ));
            }
        }
        let mut dependencies: Vec<(Rc<str>, Value)> = Vec::new();
        if self.compiler.draft != Draft::Seven {
            if let Some(map) = node.get("dependentRequired").and_then(as_object) {
                for (key, dependency) in map.iter() {
                    dependencies.push((Rc::clone(key), dependency.clone()));
                }
            }
        }
        if let Some(map) = node.get("dependencies").and_then(as_object) {
            for (key, dependency) in map.iter() {
                dependencies.push((Rc::clone(key), dependency.clone()));
            }
        }
        for (key, dependency) in &dependencies {
            if value.get(key).is_none() {
                continue;
            }
            match dependency {
                Value::Array(items) => {
                    for name in items.iter().filter_map(Value::as_str_value) {
                        if value.get(name).is_none() {
                            out.push(error(
                                &pointer(path, name),
                                "dependentRequired",
                                &format!("required when {key} is present"),
                            ));
                        }
                    }
                }
                other => self.walk(&JsonSchema::from(other), base, value, path, out),
            }
        }
        if self.compiler.draft != Draft::Seven {
            if let Some(map) = node.get("dependentSchemas").and_then(as_object) {
                for (key, schema) in map.iter() {
                    if value.get(key).is_some() {
                        self.walk(&JsonSchema::from(schema), base, value, path, out);
                    }
                }
            }
        }
    }

    fn walk_array(
        &self,
        node: &JsonSchema,
        base: &str,
        value: &Value,
        path: &str,
        out: &mut Vec<ValidationError>,
    ) {
        let items = value.items();
        let (prefix, rest) = match node.get("items") {
            Some(Value::Array(list)) => (
                list.as_slice().to_vec(),
                node.get("additionalItems").cloned(),
            ),
            _ => {
                let prefix: Vec<Value> = match (self.compiler.draft, node.get("prefixItems")) {
                    (Draft::Draft2020_12, Some(Value::Array(list))) => list.as_slice().to_vec(),
                    _ => Vec::new(),
                };
                (prefix, node.get("items").cloned())
            }
        };
        for (index, item) in items.iter().enumerate() {
            let schema = match prefix.get(index) {
                Some(schema) => Some(schema.clone()),
                None => rest.clone(),
            };
            if let Some(schema) = schema {
                self.walk(
                    &JsonSchema::from(&schema),
                    base,
                    item,
                    &format!("{path}/{index}"),
                    out,
                );
            }
        }
        if let Some(min) = node.get("minItems").and_then(as_usize) {
            if items.len() < min {
                out.push(error(
                    path,
                    "minItems",
                    &format!("expected at least {min} items"),
                ));
            }
        }
        if let Some(max) = node.get("maxItems").and_then(as_usize) {
            if items.len() > max {
                out.push(error(
                    path,
                    "maxItems",
                    &format!("expected at most {max} items"),
                ));
            }
        }
        if node.get("uniqueItems") == Some(&Value::Bool(true)) && !unique_check(value) {
            out.push(error(path, "uniqueItems", "expected unique items"));
        }
        if let Some(contains) = node.get("contains") {
            let (min, max) = if self.compiler.draft == Draft::Seven {
                (1, None)
            } else {
                (
                    node.get("minContains").and_then(as_usize).unwrap_or(1),
                    node.get("maxContains").and_then(as_usize),
                )
            };
            let check = match self.compiler.check(&JsonSchema::from(contains), base) {
                Ok(check) => check,
                Err(_) => return,
            };
            if !contains_check(check, min, max)(value) {
                out.push(error(path, "contains", &contains_message(min, max)));
            }
        }
    }

    fn walk_union(
        &self,
        branches: &[Value],
        base: &str,
        value: &Value,
        path: &str,
        out: &mut Vec<ValidationError>,
        keyword: &str,
    ) {
        let matches = branches
            .iter()
            .filter(|branch| self.ok(&JsonSchema::from(*branch), base, value))
            .count();
        let exactly_one = keyword == "oneOf";
        if matches == 1 || (!exactly_one && matches > 0) {
            return;
        }
        if matches > 1 {
            out.push(error(path, keyword, "matches more than one alternative"));
            return;
        }
        // A tagged union reports the branch its tag selects; otherwise the branch whose first error is
        // deepest.
        if let Some((key, values)) = self.tag_of(branches, base) {
            if value.is_object() {
                let tag = value.get(&key).cloned().unwrap_or(Value::Undefined);
                match values
                    .iter()
                    .position(|candidate| crate::value::deep_equal(candidate, &tag))
                {
                    Some(index) => {
                        self.walk(&JsonSchema::from(&branches[index]), base, value, path, out);
                    }
                    None => out.push(error(
                        &pointer(path, &key),
                        keyword,
                        &format!("expected one of {}", list_values(&values)),
                    )),
                }
                return;
            }
        }
        // An object is blamed on the branch that declares most of its properties, then on the branch whose
        // first error is deepest.
        let mut best: Option<(Vec<ValidationError>, usize)> = None;
        for branch in branches {
            let mut errors = Vec::new();
            self.walk(&JsonSchema::from(branch), base, value, path, &mut errors);
            if errors.is_empty() {
                continue;
            }
            let declared = if value.is_object() {
                self.declared_keys(branch, base, value)
            } else {
                0
            };
            let better = match &best {
                None => true,
                Some((best_errors, best_declared)) => {
                    declared > *best_declared
                        || (declared == *best_declared
                            && errors[0].path.len() > best_errors[0].path.len())
                }
            };
            if better {
                best = Some((errors, declared));
            }
        }
        match best {
            Some((errors, _)) => out.extend(errors),
            None => out.push(error(path, keyword, "matches no alternative")),
        }
    }

    /// How many of the keys of `value` the branch `schema` (through a `$ref`) declares in `properties`.
    fn declared_keys(&self, schema: &Value, base: &str, value: &Value) -> usize {
        let node = match (schema, JsonSchema::from(schema)) {
            (Value::Object(_), schema) => match schema.get("$ref").and_then(Value::as_str_value) {
                Some(reference) => {
                    let ref_base = self.compiler.resolver.base_for(&schema, base);
                    match self.compiler.resolver.resolve(reference, &ref_base) {
                        Ok(target) => target.node,
                        Err(_) => schema,
                    }
                }
                None => schema,
            },
            _ => return 0,
        };
        let Some(properties) = node.get("properties").and_then(as_object) else {
            return 0;
        };
        value
            .properties()
            .iter()
            .filter(|(key, _)| properties.has(key))
            .count()
    }

    fn tag_of(&self, branches: &[Value], base: &str) -> Option<(Rc<str>, Vec<Value>)> {
        let resolved: Vec<JsonSchema> = branches
            .iter()
            .map(|branch| {
                let schema = JsonSchema::from(branch);
                match schema.get("$ref").and_then(Value::as_str_value) {
                    Some(reference) => {
                        let ref_base = self.compiler.resolver.base_for(&schema, base);
                        match self.compiler.resolver.resolve(reference, &ref_base) {
                            Ok(target) => target.node,
                            Err(_) => schema,
                        }
                    }
                    None => schema,
                }
            })
            .collect();
        let first = resolved
            .first()
            .and_then(|schema| schema.get("properties").and_then(as_object))?;
        for (key, _) in first.iter() {
            let values: Vec<Option<Value>> = resolved
                .iter()
                .map(|schema| {
                    let properties = schema.get("properties").and_then(as_object)?;
                    let tag = JsonSchema::from(properties.get(key)?);
                    tag.get("const").cloned()
                })
                .collect();
            let primitive = values.iter().all(|value| {
                value
                    .as_ref()
                    .is_some_and(|value| !matches!(value, Value::Object(_) | Value::Array(_)))
            });
            if !primitive {
                continue;
            }
            let values: Vec<Value> = values.into_iter().flatten().collect();
            let distinct = values.iter().enumerate().all(|(index, value)| {
                !values[..index]
                    .iter()
                    .any(|other| crate::value::deep_equal(other, value))
            });
            if distinct {
                return Some((Rc::clone(key), values));
            }
        }
        None
    }

    fn walk_unevaluated(
        &self,
        node: &JsonSchema,
        base: &str,
        value: &Value,
        path: &str,
        out: &mut Vec<ValidationError>,
    ) {
        // `base` already applies the node's `$id`; the copy must not apply it again.
        let rest: Vec<(Rc<str>, Value)> = node
            .keywords()
            .filter(|(key, _)| {
                let key: &str = key;
                key != "unevaluatedProperties" && key != "unevaluatedItems" && key != "$id"
            })
            .map(|(key, value)| (Rc::clone(key), value.clone()))
            .collect();
        let mut annotations = crate::annotations::Annotations::new();
        // A node with only unannotated keywords evaluates nothing, which is the common case.
        let copy = JsonSchema::without(node, &rest);
        if let Ok(check) = self.compiler.annotating(&copy, base) {
            check(value, &mut annotations);
        }
        if value.is_object() {
            if let Some(unevaluated) = node.get("unevaluatedProperties") {
                if !annotations.all_props {
                    for (key, item) in value.properties() {
                        let evaluated = annotations
                            .props
                            .as_ref()
                            .is_some_and(|props| props.contains(&**key));
                        if evaluated {
                            continue;
                        }
                        if unevaluated == &Value::Bool(false) {
                            out.push(error(
                                &pointer(path, key),
                                "unevaluatedProperties",
                                "unknown field",
                            ));
                        } else {
                            self.walk(
                                &JsonSchema::from(unevaluated),
                                base,
                                item,
                                &pointer(path, key),
                                out,
                            );
                        }
                    }
                }
            }
        }
        if let Some(unevaluated) = node.get("unevaluatedItems") {
            if matches!(value, Value::Array(_)) && !annotations.all_items {
                for (index, item) in value.items().iter().enumerate().skip(annotations.items) {
                    let matched = annotations
                        .indexes
                        .as_ref()
                        .is_some_and(|indexes| indexes.contains(&index));
                    if matched {
                        continue;
                    }
                    if unevaluated == &Value::Bool(false) {
                        out.push(error(
                            &format!("{path}/{index}"),
                            "unevaluatedItems",
                            "unexpected item",
                        ));
                    } else {
                        self.walk(
                            &JsonSchema::from(unevaluated),
                            base,
                            item,
                            &format!("{path}/{index}"),
                            out,
                        );
                    }
                }
            }
        }
    }
}

fn error(path: &str, keyword: &str, message: &str) -> ValidationError {
    ValidationError {
        path: path.to_string(),
        keyword: keyword.to_string(),
        message: message.to_string(),
    }
}

/// `values` as JSON, at most `LISTED_VALUES` of them, then how many more there are.
fn list_values(values: &[Value]) -> String {
    const LISTED_VALUES: usize = 20;
    let json = crate::json::stringify(&Value::array(values.iter().cloned()));
    if values.len() <= LISTED_VALUES {
        return json;
    }
    let listed = crate::json::stringify(&Value::array(values[..LISTED_VALUES].iter().cloned()));
    format!(
        "{}, ... and {} more]",
        &listed[..listed.len() - 1],
        values.len() - LISTED_VALUES
    )
}

fn contains_message(min: usize, max: Option<usize>) -> String {
    match max {
        None => format!("expected at least {min} matching {}", plurals(min)),
        Some(0) => "expected at most 0 matching items".to_string(),
        Some(max) if min == 0 => format!("expected at most {max} matching {}", plurals(max)),
        Some(max) => format!("expected between {min} and {max} matching items"),
    }
}

fn plurals(count: usize) -> &'static str {
    if count == 1 { "item" } else { "items" }
}

/// The type name a message reports, which names an integer as `integer` and a non-finite number by its
/// JavaScript text.
fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Number(number) if !number.is_finite() => {
            if number.is_nan() {
                "NaN"
            } else if *number > 0.0 {
                "Infinity"
            } else {
                "-Infinity"
            }
        }
        Value::Number(number) if is_integer(*number) => "integer",
        other => other.type_name(),
    }
}

/// A JSON Pointer token, with `~` and `/` escaped.
fn pointer(path: &str, key: &str) -> String {
    let escaped = key.replace('~', "~0").replace('/', "~1");
    format!("{path}/{escaped}")
}

fn as_usize(value: &Value) -> Option<usize> {
    match value {
        Value::Number(number) if *number >= 0.0 && number.fract() == 0.0 => Some(*number as usize),
        _ => None,
    }
}

fn bound_of(node: &JsonSchema, keyword: &str) -> Option<NumberValue> {
    match node.get(keyword)? {
        Value::Number(number) => Some(NumberValue::Number(*number)),
        Value::BigInt(bigint) => Some(NumberValue::BigInt((**bigint).clone())),
        _ => None,
    }
}

fn node_key(node: &JsonSchema) -> usize {
    match node {
        JsonSchema::Object(object) => Rc::as_ptr(object) as usize,
        JsonSchema::True => usize::MAX,
        JsonSchema::False => usize::MAX - 1,
        JsonSchema::NotASchema(_) => usize::MAX - 2,
    }
}

/// A value's identity for the `$ref` memo: the original keys it by the value object.
fn value_key(value: &Value) -> usize {
    match value {
        Value::Object(object) => Rc::as_ptr(object) as usize,
        Value::Array(items) => Rc::as_ptr(items) as usize,
        Value::String(text) => Rc::as_ptr(text) as *const u8 as usize,
        Value::Bytes(bytes) => Rc::as_ptr(bytes) as usize,
        Value::BigInt(bigint) => Rc::as_ptr(bigint) as usize,
        Value::Null => 0,
        Value::Undefined => 1,
        Value::Bool(true) => 2,
        Value::Bool(false) => 3,
        Value::Number(number) => number.to_bits() as usize | (1 << 63),
    }
}

/// A resolved target, kept for the reader: `walk_ref` inlines the fields it needs.
type _Resolved = Resolved;
