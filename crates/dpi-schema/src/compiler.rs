// The compiler: a schema to one check closure, built once.
//
// Keywords group by the type they constrain, so a value is classified once per schema, and the common
// shapes get a specialized closure each: a closed object, an array of one item schema, a union of
// objects tagged by a `const`, a bare `type`. Everything is decided at compile time - a bound, a
// pattern, a `required` set - so checking a value walks no schema.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crate::annotations::{
    AnnotatingCheck, AnnotatingSlot, Annotations, annotate_all, annotate_any, annotate_array,
    annotate_dependent, annotate_if, annotate_object, ignore_annotations, isolate_annotations,
    scoped_annotating, unevaluated_items, unevaluated_properties, with_fresh_annotations,
};
use crate::checks::{
    Check, Guard, PatternEntry, PropertyEntry, Slot, always, and, any_check, bytes_check,
    const_check, contains_check, declared_object, dependent_required_check,
    dependent_schemas_check, enum_check, guard_array, guard_object, if_check, items_check,
    length_check, list_check, mask_check, never, not_check, number_check, one_check, open_object,
    property_count_check, property_names_check, scoped_check, string_check, tagged_check,
    type_check, type_list_check, type_mask, unique_check,
};
use crate::formats::Formats;
use crate::jsnum::NumberValue;
use crate::regex::Regex;
use crate::resolver::{Resolved, Resolver, as_object, document_of, resolve_uri};
use crate::schema::{CompileError, JsonSchema};
use crate::value::Value;

/// The draft whose semantics apply to a compile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Draft {
    /// Draft 2020-12, the default.
    Draft2020_12,
    /// Draft 7, where `$ref` overrides its siblings and `$id` behaves differently.
    Seven,
}

/// Why a node failed to compile.
pub enum CompileFailure {
    /// A node that is not a schema.
    NotASchema(String),
    /// A `$ref` that names nothing.
    Unresolved(String),
    /// The compile met a bookended `$dynamicRef` and must run again with dynamic-scope tracking.
    Restart,
}

impl From<CompileFailure> for CompileError {
    fn from(failure: CompileFailure) -> CompileError {
        match failure {
            CompileFailure::NotASchema(text) => CompileError::NotASchema(text),
            CompileFailure::Unresolved(reference) => CompileError::UnresolvedRef(reference),
            // A restart never escapes the validator, which retries before reporting an error.
            CompileFailure::Restart => CompileError::NotASchema("internal restart".to_string()),
        }
    }
}

/// One compile of a schema. Its caches and indexes are dropped with it.
pub struct Compiler {
    /// The resolver for this compile.
    pub resolver: Resolver,
    /// The draft in effect.
    pub draft: Draft,
    /// The format checks, by name; `format` is an annotation when this is `None`.
    pub formats: Option<Rc<Formats>>,
    /// Whether checks track the dynamic scope (a schema with a bookended `$dynamicRef`).
    pub dynamic: bool,
    /// The dynamic scope, a stack of resource URIs.
    pub scope: Rc<RefCell<Vec<String>>>,
    root: JsonSchema,
    /// Compiled checks by schema identity.
    cache: RefCell<HashMap<usize, Check>>,
    /// Compiled annotating checks by schema identity.
    annotating_cache: RefCell<HashMap<usize, AnnotatingCheck>>,
}

impl Compiler {
    /// A compile of `root`.
    pub fn new(
        root: JsonSchema,
        resolver: Resolver,
        formats: Option<Rc<Formats>>,
        dynamic: bool,
    ) -> Compiler {
        let draft = resolver.draft;
        Compiler {
            resolver,
            draft,
            formats,
            dynamic,
            scope: Rc::new(RefCell::new(Vec::new())),
            root,
            cache: RefCell::new(HashMap::new()),
            annotating_cache: RefCell::new(HashMap::new()),
        }
    }

    /// The check of the root schema.
    pub fn root(&self) -> Result<Check, CompileFailure> {
        self.check(&self.root, self.resolver.root_base)
    }

    /// The check of a schema, cached by identity; a recursive reference goes through an indirection.
    pub fn check(&self, node: &JsonSchema, base: &str) -> Result<Check, CompileFailure> {
        match node {
            JsonSchema::True => return Ok(always()),
            JsonSchema::False => return Ok(never()),
            JsonSchema::NotASchema(value) => {
                return Err(CompileFailure::NotASchema(crate::json::stringify(value)));
            }
            JsonSchema::Object(_) => {}
        }
        let key = node_key(node);
        if let Some(cached) = self.cache.borrow().get(&key) {
            return Ok(Rc::clone(cached));
        }
        if let Some(bare) = self.bare_type(node) {
            self.cache.borrow_mut().insert(key, Rc::clone(&bare));
            return Ok(bare);
        }
        // A recursive reference reaches the slot before it is filled, so it is filled afterwards. A build
        // that fails removes the slot again: it was never filled, and leaving it would let a later
        // `check()` call return "always false" instead of reporting the failure the first call saw.
        let slot = Slot::new();
        let indirect = Slot::check(&slot);
        self.cache.borrow_mut().insert(key, Rc::clone(&indirect));
        let check = match self.build(node, &self.resolver.base_for(node, base)) {
            Ok(check) => check,
            Err(failure) => {
                self.cache.borrow_mut().remove(&key);
                return Err(failure);
            }
        };
        slot.set(Rc::clone(&check));
        self.cache.borrow_mut().insert(key, Rc::clone(&check));
        Ok(check)
    }

    fn build(&self, node: &JsonSchema, base: &str) -> Result<Check, CompileFailure> {
        if self.draft == Draft::Seven {
            if let Some(reference) = node.get("$ref").and_then(Value::as_str_value) {
                return self.reference(reference, base);
            }
        }
        if self.draft != Draft::Seven
            && (node.has("unevaluatedProperties") || node.has("unevaluatedItems"))
        {
            let annotating = self.annotating(node, base)?;
            return Ok(with_fresh_annotations(annotating));
        }
        let check = self.plain(node, base)?;
        if self.dynamic && self.resolver.is_resource(node, base) {
            return Ok(scoped_check(
                Rc::clone(&self.scope),
                base.to_string(),
                check,
            ));
        }
        Ok(check)
    }

    /// The check of a schema that is only a `type` string (with annotations), `always` for one with no
    /// assertion at all; `None` for every other schema. These are the most common subschemas - every
    /// `{ type: "string" }` a builder emits - so they are shared rather than built.
    fn bare_type(&self, node: &JsonSchema) -> Option<Check> {
        match self.bare_type_name(node) {
            Bare::Type(name) => Some(type_check(name)),
            Bare::Any => Some(always()),
            Bare::Other => None,
        }
    }

    /// What a schema that carries no assertion but `type` is.
    ///
    /// The name is interned to a `&'static str`, because the original's `TYPE_CHECKS.get(name)` answers
    /// `undefined` for a name it does not know, and an unknown `type` is therefore not a bare schema: it
    /// compiles into a check that always fails.
    fn bare_type_name(&self, node: &JsonSchema) -> Bare {
        let mut kind: Option<&'static str> = None;
        for (keyword, value) in node.keywords() {
            if &**keyword == "type" {
                let Some(name) = value.as_str_value() else {
                    return Bare::Other;
                };
                match type_name(name) {
                    Some(name) => kind = Some(name),
                    None => return Bare::Other,
                }
            } else if !NEUTRAL_KEYWORDS.contains(&&**keyword) {
                return Bare::Other;
            }
        }
        match kind {
            Some(name) => Bare::Type(name),
            None => Bare::Any,
        }
    }

    /// Every keyword of `node`, not tracking annotations.
    fn plain(&self, node: &JsonSchema, base: &str) -> Result<Check, CompileFailure> {
        let mut parts: Vec<Check> = Vec::new();
        let types: Option<Vec<&str>> = match node.get("type") {
            Some(Value::String(name)) => Some(vec![name]),
            Some(Value::Array(items)) => {
                Some(items.iter().filter_map(Value::as_str_value).collect())
            }
            _ => None,
        };
        let single = match types.as_deref() {
            Some([name]) => Some(*name),
            _ => None,
        };
        let mut type_in_group = false;
        if single == Some("bytes") {
            parts.push(bytes_check(
                usize_of(node, "minLength").unwrap_or(0),
                usize_of(node, "maxLength"),
            ));
            type_in_group = true;
        } else {
            let string = self.string_group(node, single == Some("string"));
            type_in_group |= single == Some("string") && string.is_some();
            parts.extend(string);

            let mode = match single {
                Some("number") => 1,
                Some("integer") => 2,
                Some("bigint") => 3,
                _ => 0,
            };
            let numeric = matches!(single, Some("number" | "integer" | "bigint"));
            let number = self.number_group(node, mode);
            type_in_group |= numeric && number.is_some();
            parts.extend(number);

            let object = self.object_group(node, base, single == Some("object"))?;
            type_in_group |= single == Some("object") && object.is_some();
            parts.extend(object);

            let array = self.array_group(node, base, single == Some("array"))?;
            type_in_group |= single == Some("array") && array.is_some();
            parts.extend(array);
        }
        if let Some(types) = &types {
            if !type_in_group {
                parts.insert(0, type_list_check(types));
            }
        }
        self.in_place(node, base, &mut parts)?;
        Ok(and(parts))
    }

    // The keywords that apply to the value itself, whatever its type.
    fn in_place(
        &self,
        node: &JsonSchema,
        base: &str,
        parts: &mut Vec<Check>,
    ) -> Result<(), CompileFailure> {
        if let Some(Value::Array(values)) = node.get("enum") {
            parts.push(enum_check(values.iter().cloned().collect()));
        }
        if node.has("const") {
            let constant = node.get("const").cloned().unwrap_or(Value::Null);
            parts.push(const_check(constant));
        }
        if let Some(Value::Array(branches)) = node.get("allOf") {
            let mut all = Vec::with_capacity(branches.len());
            for branch in branches.iter() {
                all.push(self.check(&JsonSchema::from(branch), base)?);
            }
            parts.push(and(all));
        }
        if let Some(Value::Array(branches)) = node.get("anyOf") {
            parts.push(self.union(branches, base, false)?);
        }
        if let Some(Value::Array(branches)) = node.get("oneOf") {
            parts.push(self.union(branches, base, true)?);
        }
        if let Some(not) = node.get("not") {
            parts.push(not_check(self.check(&JsonSchema::from(not), base)?));
        }
        if node.has("if") && (node.has("then") || node.has("else")) {
            let then = match node.get("then") {
                Some(then) => self.check(&JsonSchema::from(then), base)?,
                None => always(),
            };
            let otherwise = match node.get("else") {
                Some(otherwise) => self.check(&JsonSchema::from(otherwise), base)?,
                None => always(),
            };
            let condition =
                self.check(&JsonSchema::from(node.get("if").expect("checked")), base)?;
            parts.push(if_check(condition, then, otherwise));
        }
        if let Some(reference) = node.get("$ref").and_then(Value::as_str_value) {
            parts.push(self.reference(reference, base)?);
        }
        if self.draft != Draft::Seven {
            if let Some(reference) = node.get("$dynamicRef").and_then(Value::as_str_value) {
                parts.push(self.dynamic_reference(reference, base)?);
            }
        }
        Ok(())
    }

    fn union(
        &self,
        branches: &[Value],
        base: &str,
        exactly_one: bool,
    ) -> Result<Check, CompileFailure> {
        if let Some(check) = const_union(branches, exactly_one) {
            return Ok(check);
        }
        if let Some(check) = self.tagged(branches, base)? {
            return Ok(check);
        }
        // `anyOf`'s bare-type branches (which `nullable` emits) run as one mask test instead of a call
        // each. `oneOf` cannot use it: two branches of the same type would both match.
        // A bare branch is recognized from the branch itself, so no `JsonSchema` borrows it.
        let mut types: Vec<&str> = Vec::new();
        let mut checks: Vec<Check> = Vec::new();
        for branch in branches {
            let schema = JsonSchema::from(branch);
            match (!exactly_one).then(|| self.bare_type_name(&schema)) {
                Some(Bare::Type(name)) => types.push(name),
                _ => checks.push(self.check(&JsonSchema::from(branch), base)?),
            }
        }
        if types.is_empty() {
            return Ok(if exactly_one {
                one_check(checks)
            } else {
                any_check(checks)
            });
        }
        let mask = type_mask(&types);
        if checks.is_empty() {
            return Ok(mask_check(mask));
        }
        let rest = if checks.len() == 1 {
            checks.into_iter().next().expect("one check")
        } else {
            any_check(checks)
        };
        Ok(Rc::new(move |value: &Value| {
            value.type_bits() & mask != 0 || rest(value)
        }))
    }

    fn reference(&self, reference: &str, base: &str) -> Result<Check, CompileFailure> {
        let target = self.resolve(reference, base)?;
        let check = self.check(&target.node, &target.base)?;
        if self.dynamic && target.base != base {
            return Ok(scoped_check(Rc::clone(&self.scope), target.base, check));
        }
        Ok(check)
    }

    fn resolve(&self, reference: &str, base: &str) -> Result<Resolved, CompileFailure> {
        self.resolver
            .resolve(reference, base)
            .map_err(|error| CompileFailure::Unresolved(error.0))
    }

    /// `$dynamicRef`: the initial target is a fallback, and the dynamic scope decides at run time.
    ///
    /// Every `$dynamicAnchor` with the referenced name is compiled here rather than on first lookup: the
    /// set is known once the schema is indexed and is small, and compiling it up front keeps the check a
    /// plain closure over a map, with no compiler reference to keep alive. A `$dynamicRef` that is not
    /// bookended is an ordinary reference.
    fn dynamic_reference(&self, reference: &str, base: &str) -> Result<Check, CompileFailure> {
        let Some((initial, name)) = self.bookended(reference, base)? else {
            return self.reference(reference, base);
        };
        let fallback = self.check(&initial.node, &initial.base)?;
        self.resolver.ensure_indexed();
        let suffix = format!("#{name}");
        let anchors: Vec<(String, JsonSchema)> = self
            .resolver
            .dynamic_anchors
            .borrow()
            .iter()
            .filter(|(key, _)| key.ends_with(&suffix))
            .map(|(key, node)| (key.clone(), node.clone()))
            .collect();
        let mut targets: HashMap<String, Check> = HashMap::new();
        for (key, node) in anchors {
            let document = document_of(&key).to_string();
            let anchor_base = self
                .resolver
                .base_of
                .borrow()
                .get(&node_key(&node))
                .cloned()
                .unwrap_or_else(|| document.clone());
            // A target that fails to compile is left out, so the lookup falls through to the fallback
            // rather than failing a value the initial target accepts.
            if let Ok(check) = self.check(&node, &anchor_base) {
                targets.insert(document, check);
            }
        }
        let scope = Rc::clone(&self.scope);
        Ok(Rc::new(move |value: &Value| {
            // The scope is copied out before any check runs, because a nested resource pushes onto it.
            let scopes: Vec<String> = scope.borrow().clone();
            for uri in &scopes {
                if let Some(check) = targets.get(uri) {
                    return check(value);
                }
            }
            fallback(value)
        }))
    }

    /// The initial target and anchor name of a `$dynamicRef` that resolves dynamically, or `None` for a
    /// plain reference.
    fn bookended(
        &self,
        reference: &str,
        base: &str,
    ) -> Result<Option<(Resolved, String)>, CompileFailure> {
        let initial = self.resolve(reference, base)?;
        let uri = resolve_uri(reference, base);
        let name = uri
            .get(document_of(&uri).len() + 1..)
            .unwrap_or_default()
            .to_string();
        let anchored = initial
            .node
            .get("$dynamicAnchor")
            .and_then(Value::as_str_value)
            .is_some_and(|anchor| anchor == name);
        if name.is_empty() || name.starts_with('/') || !anchored {
            return Ok(None);
        }
        if !self.dynamic {
            return Err(CompileFailure::Restart);
        }
        Ok(Some((initial, name)))
    }

    /// `anyOf`/`oneOf` whose branches are all objects with a distinct required `const` on one key: the tag
    /// picks the branch, so only the selected one is checked.
    fn tagged(&self, branches: &[Value], base: &str) -> Result<Option<Check>, CompileFailure> {
        if branches.len() < 2 {
            return Ok(None);
        }
        let mut resolved = Vec::with_capacity(branches.len());
        for branch in branches {
            let schema = JsonSchema::from(branch);
            if !matches!(schema, JsonSchema::Object(_)) {
                return Ok(None);
            }
            // A branch that is only a `$ref` is followed, so its tag is the target's.
            let node = match (
                schema.object().map(|object| object.len()),
                schema.get("$ref"),
            ) {
                (Some(1), Some(Value::String(reference))) => {
                    let ref_base = self.resolver.base_for(&schema, base);
                    self.resolve(reference, &ref_base)?.node
                }
                _ => schema,
            };
            if !matches!(node, JsonSchema::Object(_)) {
                return Ok(None);
            }
            resolved.push(node);
        }
        let Some(first) = resolved[0].get("properties").and_then(as_object) else {
            return Ok(None);
        };
        for (key, _) in first.iter() {
            let tags: Vec<Option<Value>> =
                resolved.iter().map(|schema| tag_of(schema, key)).collect();
            if tags.iter().any(Option::is_none) {
                continue;
            }
            let tags: Vec<Value> = tags.into_iter().flatten().collect();
            let distinct = tags.iter().enumerate().all(|(index, tag)| {
                !tags[..index]
                    .iter()
                    .any(|other| crate::value::deep_equal(other, tag))
            });
            if !distinct {
                continue;
            }
            let mut checks = Vec::with_capacity(branches.len());
            for branch in branches {
                checks.push(self.check(&JsonSchema::from(branch), base)?);
            }
            return Ok(Some(tagged_check(Rc::clone(key), tags, checks)));
        }
        Ok(None)
    }

    fn string_group(&self, node: &JsonSchema, strict: bool) -> Option<Check> {
        let min = usize_of(node, "minLength").unwrap_or(0);
        let max = usize_of(node, "maxLength");
        let pattern = node
            .get("pattern")
            .and_then(Value::as_str_value)
            .map(shared_regex);
        let format = node
            .get("format")
            .and_then(Value::as_str_value)
            .and_then(|name| self.formats.as_ref().and_then(|formats| formats.get(name)));
        if min == 0 && max.is_none() && pattern.is_none() && format.is_none() {
            return None;
        }
        Some(string_check(strict, min, max, pattern, format))
    }

    fn number_group(&self, node: &JsonSchema, mode: u8) -> Option<Check> {
        let min = bound(node.get("minimum"));
        let max = bound(node.get("maximum"));
        let exclusive_min = bound(node.get("exclusiveMinimum"));
        let exclusive_max = bound(node.get("exclusiveMaximum"));
        let multiple_of = bound(node.get("multipleOf"));
        if [
            min.as_ref(),
            max.as_ref(),
            exclusive_min.as_ref(),
            exclusive_max.as_ref(),
            multiple_of.as_ref(),
        ]
        .iter()
        .all(|bound| bound.is_none())
        {
            return None;
        }
        Some(number_check(
            mode,
            min,
            max,
            exclusive_min,
            exclusive_max,
            multiple_of,
        ))
    }

    fn object_group(
        &self,
        node: &JsonSchema,
        base: &str,
        strict: bool,
    ) -> Result<Option<Check>, CompileFailure> {
        let only_core = OBJECT_EXTRAS.iter().all(|keyword| !node.has(keyword));
        // A schema with only the core object keywords gets one closure that also does the type guard.
        let core = self.object_core(
            node,
            base,
            if only_core {
                if strict { Guard::Strict } else { Guard::Loose }
            } else {
                Guard::None
            },
        )?;
        if only_core {
            return Ok(core);
        }
        let mut parts: Vec<Check> = core.into_iter().collect();
        if let Some(names) = node.get("propertyNames") {
            parts.push(property_names_check(
                self.check(&JsonSchema::from(names), base)?,
            ));
        }
        let min = usize_of(node, "minProperties");
        let max = usize_of(node, "maxProperties");
        if min.is_some() || max.is_some() {
            parts.push(property_count_check(min.unwrap_or(0), max));
        }
        let mut dependent_required: Vec<(Rc<str>, Vec<Rc<str>>)> = Vec::new();
        let mut dependent_schemas: Vec<(Rc<str>, Check)> = Vec::new();
        if self.draft != Draft::Seven {
            for (key, list) in entries(node.get("dependentRequired")) {
                if let Value::Array(items) = list {
                    let names = items
                        .iter()
                        .filter_map(Value::as_str_value)
                        .map(Rc::from)
                        .collect();
                    dependent_required.push((key, names));
                }
            }
            for (key, schema) in entries(node.get("dependentSchemas")) {
                dependent_schemas.push((key, self.check(&JsonSchema::from(&schema), base)?));
            }
        }
        for (key, dependency) in entries(node.get("dependencies")) {
            match dependency {
                Value::Array(items) => {
                    let names = items
                        .iter()
                        .filter_map(Value::as_str_value)
                        .map(Rc::from)
                        .collect();
                    dependent_required.push((key, names));
                }
                other => {
                    dependent_schemas.push((key, self.check(&JsonSchema::from(&other), base)?))
                }
            }
        }
        if !dependent_required.is_empty() {
            parts.push(dependent_required_check(dependent_required));
        }
        if !dependent_schemas.is_empty() {
            parts.push(dependent_schemas_check(dependent_schemas));
        }
        if parts.is_empty() {
            return Ok(if strict {
                Some(type_check("object"))
            } else {
                None
            });
        }
        Ok(Some(guard_object(and(parts), strict)))
    }

    fn object_core(
        &self,
        node: &JsonSchema,
        base: &str,
        guard: Guard,
    ) -> Result<Option<Check>, CompileFailure> {
        let properties = node.get("properties").and_then(as_object);
        let required: Vec<&str> = match node.get("required") {
            Some(Value::Array(items)) => items.iter().filter_map(Value::as_str_value).collect(),
            _ => Vec::new(),
        };
        let pattern_properties = node.get("patternProperties").and_then(as_object);
        let extra = node.get("additionalProperties");
        let property_count = properties.map_or(0, |properties| properties.len());
        let pattern_count = pattern_properties.map_or(0, |patterns| patterns.len());
        if property_count + required.len() + pattern_count == 0
            && matches!(extra, None | Some(Value::Bool(true)))
        {
            return Ok(None);
        }
        let mut entries: Vec<PropertyEntry> = Vec::new();
        if let Some(properties) = properties {
            for (key, schema) in properties.iter() {
                entries.push(PropertyEntry {
                    name: Rc::clone(key),
                    check: self.check(&JsonSchema::from(schema), base)?,
                    required: required.iter().any(|name| *name == &**key),
                });
            }
        }
        let extra_required: Vec<Rc<str>> = required
            .iter()
            .filter(|name| !properties.is_some_and(|properties| properties.has(name)))
            .map(|name| Rc::from(*name))
            .collect();
        let mut patterns: Vec<PatternEntry> = Vec::new();
        if let Some(pattern_properties) = pattern_properties {
            for (key, schema) in pattern_properties.iter() {
                patterns.push(PatternEntry {
                    pattern: shared_regex(key),
                    check: self.check(&JsonSchema::from(schema), base)?,
                });
            }
        }
        let additional = match extra {
            None | Some(Value::Bool(true)) => None,
            Some(extra) => Some(self.check(&JsonSchema::from(extra), base)?),
        };
        let closed = extra == Some(&Value::Bool(false));
        if patterns.is_empty() && extra_required.is_empty() && (additional.is_none() || closed) {
            let required_count = entries.iter().filter(|entry| entry.required).count();
            return Ok(Some(declared_object(
                entries,
                required_count,
                closed,
                guard,
            )));
        }
        Ok(Some(open_object(
            entries,
            extra_required,
            patterns,
            additional,
            guard,
        )))
    }

    fn array_group(
        &self,
        node: &JsonSchema,
        base: &str,
        strict: bool,
    ) -> Result<Option<Check>, CompileFailure> {
        // Draft 7 writes a tuple as an `items` array with `additionalItems` after it; 2020-12 writes
        // `prefixItems` and `items`.
        let (prefix, rest): (Vec<Value>, Option<Value>) = match node.get("items") {
            Some(Value::Array(items)) => (
                items.as_slice().to_vec(),
                node.get("additionalItems").cloned(),
            ),
            _ => {
                let prefix: Vec<Value> = match (self.draft, node.get("prefixItems")) {
                    (Draft::Draft2020_12, Some(Value::Array(items))) => items.as_slice().to_vec(),
                    _ => Vec::new(),
                };
                (prefix, node.get("items").cloned())
            }
        };
        let mut prefix_checks = Vec::with_capacity(prefix.len());
        for schema in &prefix {
            prefix_checks.push(self.check(&JsonSchema::from(schema), base)?);
        }
        let rest_check = match &rest {
            None | Some(Value::Bool(true)) => None,
            Some(rest) => Some(self.check(&JsonSchema::from(rest), base)?),
        };
        let min = usize_of(node, "minItems");
        let max = usize_of(node, "maxItems");
        if !node.has("contains")
            && node.get("uniqueItems") != Some(&Value::Bool(true))
            && (!prefix_checks.is_empty() || rest_check.is_some())
        {
            // The common array: one closure for the guard, the length bounds and the items.
            let guard = if strict { Guard::Strict } else { Guard::Loose };
            return Ok(Some(list_check(
                guard,
                min.unwrap_or(0),
                max,
                prefix_checks,
                rest_check,
            )));
        }
        let mut parts: Vec<Check> = Vec::new();
        if !prefix_checks.is_empty() || rest_check.is_some() {
            parts.push(items_check(prefix_checks, rest_check));
        }
        if min.is_some() || max.is_some() {
            parts.push(length_check(min.unwrap_or(0), max));
        }
        if let Some(contains) = node.get("contains") {
            let (min_contains, max_contains) = if self.draft == Draft::Seven {
                (1, None)
            } else {
                (
                    usize_of(node, "minContains").unwrap_or(1),
                    usize_of(node, "maxContains"),
                )
            };
            parts.push(contains_check(
                self.check(&JsonSchema::from(contains), base)?,
                min_contains,
                max_contains,
            ));
        }
        if node.get("uniqueItems") == Some(&Value::Bool(true)) {
            parts.push(Rc::new(unique_check));
        }
        if parts.is_empty() {
            return Ok(if strict {
                Some(type_check("array"))
            } else {
                None
            });
        }
        Ok(Some(guard_array(and(parts), strict)))
    }

    /// The annotating check of a schema evaluated in place (only below `unevaluatedProperties` or
    /// `unevaluatedItems`).
    pub fn annotating(
        &self,
        node: &JsonSchema,
        base: &str,
    ) -> Result<AnnotatingCheck, CompileFailure> {
        match node {
            JsonSchema::True => return Ok(crate::annotations::annotating_true()),
            JsonSchema::False => return Ok(crate::annotations::annotating_false()),
            JsonSchema::NotASchema(value) => {
                return Err(CompileFailure::NotASchema(crate::json::stringify(value)));
            }
            JsonSchema::Object(_) => {}
        }
        let key = node_key(node);
        if let Some(cached) = self.annotating_cache.borrow().get(&key) {
            return Ok(Rc::clone(cached));
        }
        let slot = AnnotatingSlot::new();
        let indirect = AnnotatingSlot::check(&slot);
        self.annotating_cache
            .borrow_mut()
            .insert(key, Rc::clone(&indirect));
        let check = match self.build_annotating(node, &self.resolver.base_for(node, base)) {
            Ok(check) => check,
            Err(failure) => {
                self.annotating_cache.borrow_mut().remove(&key);
                return Err(failure);
            }
        };
        slot.set(Rc::clone(&check));
        self.annotating_cache
            .borrow_mut()
            .insert(key, Rc::clone(&check));
        Ok(check)
    }

    fn build_annotating(
        &self,
        node: &JsonSchema,
        base: &str,
    ) -> Result<AnnotatingCheck, CompileFailure> {
        let mut rest: Vec<(Rc<str>, Value)> = Vec::new();
        let mut annotates = false;
        for (key, value) in node.keywords() {
            if ANNOTATING.contains(&&**key) {
                annotates = true;
            } else {
                rest.push((Rc::clone(key), value.clone()));
            }
        }
        let plain = self.plain(&JsonSchema::without(node, &rest), base)?;
        let mut parts: Vec<AnnotatingCheck> = Vec::new();
        if annotates {
            self.annotating_parts(node, base, &mut parts)?;
        }
        let all = if parts.is_empty() {
            ignore_annotations(plain)
        } else {
            annotate_all(plain, parts)
        };
        let own = if node.has("unevaluatedProperties") || node.has("unevaluatedItems") {
            isolate_annotations(all)
        } else {
            all
        };
        if self.dynamic && self.resolver.is_resource(node, base) {
            return Ok(scoped_annotating(
                Rc::clone(&self.scope),
                base.to_string(),
                own,
            ));
        }
        Ok(own)
    }

    fn annotating_parts(
        &self,
        node: &JsonSchema,
        base: &str,
        parts: &mut Vec<AnnotatingCheck>,
    ) -> Result<(), CompileFailure> {
        if node.has("properties")
            || node.has("patternProperties")
            || node.has("additionalProperties")
        {
            let mut props: Vec<(Rc<str>, Check)> = Vec::new();
            if let Some(properties) = node.get("properties").and_then(as_object) {
                for (key, schema) in properties.iter() {
                    props.push((Rc::clone(key), self.check(&JsonSchema::from(schema), base)?));
                }
            }
            let mut patterns: Vec<(Rc<Regex>, Check)> = Vec::new();
            if let Some(pattern_properties) = node.get("patternProperties").and_then(as_object) {
                for (key, schema) in pattern_properties.iter() {
                    patterns.push((
                        shared_regex(key),
                        self.check(&JsonSchema::from(schema), base)?,
                    ));
                }
            }
            let extra = match node.get("additionalProperties") {
                None => None,
                Some(extra) => Some(self.check(&JsonSchema::from(extra), base)?),
            };
            parts.push(annotate_object(props, patterns, extra));
        }
        if node.has("prefixItems") || node.has("items") || node.has("contains") {
            let prefix_values: Vec<Value> = match (node.get("prefixItems"), node.get("items")) {
                (Some(Value::Array(items)), _) => items.as_slice().to_vec(),
                (None, Some(Value::Array(items))) => items.as_slice().to_vec(),
                _ => Vec::new(),
            };
            let rest = match node.get("items") {
                Some(Value::Array(_)) => node.get("additionalItems").cloned(),
                items => items.cloned(),
            };
            let mut prefix = Vec::with_capacity(prefix_values.len());
            for schema in &prefix_values {
                prefix.push(self.check(&JsonSchema::from(schema), base)?);
            }
            let rest = match &rest {
                Some(rest) => Some(self.check(&JsonSchema::from(rest), base)?),
                None => None,
            };
            let contains = match node.get("contains") {
                Some(contains) => Some(self.check(&JsonSchema::from(contains), base)?),
                None => None,
            };
            parts.push(annotate_array(
                prefix,
                rest,
                contains,
                usize_of(node, "minContains").unwrap_or(1),
                usize_of(node, "maxContains"),
            ));
        }
        if let Some(Value::Array(branches)) = node.get("allOf") {
            for branch in branches.iter() {
                parts.push(self.annotating(&JsonSchema::from(branch), base)?);
            }
        }
        for keyword in ["anyOf", "oneOf"] {
            if let Some(Value::Array(branches)) = node.get(keyword) {
                let mut checks = Vec::with_capacity(branches.len());
                for branch in branches.iter() {
                    checks.push(self.annotating(&JsonSchema::from(branch), base)?);
                }
                parts.push(annotate_any(checks, keyword == "oneOf"));
            }
        }
        if let Some(condition) = node.get("if") {
            let condition = self.annotating(&JsonSchema::from(condition), base)?;
            let then = match node.get("then") {
                Some(then) => Some(self.annotating(&JsonSchema::from(then), base)?),
                None => None,
            };
            let otherwise = match node.get("else") {
                Some(otherwise) => Some(self.annotating(&JsonSchema::from(otherwise), base)?),
                None => None,
            };
            parts.push(annotate_if(condition, then, otherwise));
        }
        if let Some(reference) = node.get("$ref").and_then(Value::as_str_value) {
            parts.push(self.annotating_reference(reference, base)?);
        }
        if let Some(reference) = node.get("$dynamicRef").and_then(Value::as_str_value) {
            parts.push(self.annotating_dynamic_reference(reference, base)?);
        }
        for (key, schema) in entries(node.get("dependentSchemas")) {
            parts.push(annotate_dependent(
                key,
                self.annotating(&JsonSchema::from(&schema), base)?,
            ));
        }
        if let Some(unevaluated) = node.get("unevaluatedProperties") {
            parts.push(unevaluated_properties(
                self.check(&JsonSchema::from(unevaluated), base)?,
            ));
        }
        if let Some(unevaluated) = node.get("unevaluatedItems") {
            parts.push(unevaluated_items(
                self.check(&JsonSchema::from(unevaluated), base)?,
            ));
        }
        Ok(())
    }

    fn annotating_reference(
        &self,
        reference: &str,
        base: &str,
    ) -> Result<AnnotatingCheck, CompileFailure> {
        let target = self.resolve(reference, base)?;
        let check = self.annotating(&target.node, &target.base)?;
        if self.dynamic && target.base != base {
            return Ok(scoped_annotating(
                Rc::clone(&self.scope),
                target.base,
                check,
            ));
        }
        Ok(check)
    }

    /// The annotating form of `$dynamicRef`, resolved the same way as the plain one.
    fn annotating_dynamic_reference(
        &self,
        reference: &str,
        base: &str,
    ) -> Result<AnnotatingCheck, CompileFailure> {
        let Some((initial, name)) = self.bookended(reference, base)? else {
            return self.annotating_reference(reference, base);
        };
        let fallback = self.annotating(&initial.node, &initial.base)?;
        self.resolver.ensure_indexed();
        let suffix = format!("#{name}");
        let anchors: Vec<(String, JsonSchema)> = self
            .resolver
            .dynamic_anchors
            .borrow()
            .iter()
            .filter(|(key, _)| key.ends_with(&suffix))
            .map(|(key, node)| (key.clone(), node.clone()))
            .collect();
        let mut targets: HashMap<String, AnnotatingCheck> = HashMap::new();
        for (key, node) in anchors {
            let document = document_of(&key).to_string();
            let anchor_base = self
                .resolver
                .base_of
                .borrow()
                .get(&node_key(&node))
                .cloned()
                .unwrap_or_else(|| document.clone());
            if let Ok(check) = self.annotating(&node, &anchor_base) {
                targets.insert(document, check);
            }
        }
        let scope = Rc::clone(&self.scope);
        Ok(Rc::new(
            move |value: &Value, annotations: &mut Annotations| {
                let scopes: Vec<String> = scope.borrow().clone();
                for uri in &scopes {
                    if let Some(check) = targets.get(uri) {
                        return check(value, annotations);
                    }
                }
                fallback(value, annotations)
            },
        ))
    }
}

/// What a schema that carries no assertion but `type` is.
enum Bare {
    /// Exactly one known `type` name.
    Type(&'static str),
    /// No assertion at all.
    Any,
    /// Something else, including an unknown `type` name.
    Other,
}

/// The interned form of a `type` name, or `None` for a name the original does not know.
fn type_name(name: &str) -> Option<&'static str> {
    match name {
        "string" => Some("string"),
        "number" => Some("number"),
        "integer" => Some("integer"),
        "boolean" => Some("boolean"),
        "null" => Some("null"),
        "array" => Some("array"),
        "object" => Some("object"),
        "bytes" => Some("bytes"),
        "bigint" => Some("bigint"),
        "undefined" => Some("undefined"),
        _ => None,
    }
}

/// Keywords that never affect a check.
const NEUTRAL_KEYWORDS: &[&str] = &[
    "$schema",
    "$comment",
    "title",
    "description",
    "default",
    "examples",
    "deprecated",
    "readOnly",
    "writeOnly",
    "$defs",
    "definitions",
    "contentEncoding",
    "contentMediaType",
    "minContains",
    "maxContains",
    "$vocabulary",
    "$anchor",
    "$dynamicAnchor",
    "$id",
];

// The object keywords besides the core (properties, required, patternProperties, additionalProperties).
const OBJECT_EXTRAS: &[&str] = &[
    "propertyNames",
    "minProperties",
    "maxProperties",
    "dependentRequired",
    "dependentSchemas",
    "dependencies",
];

// The keywords an annotating check handles itself; every other keyword compiles into its plain part.
const ANNOTATING: &[&str] = &[
    "properties",
    "patternProperties",
    "additionalProperties",
    "prefixItems",
    "items",
    "additionalItems",
    "contains",
    "minContains",
    "maxContains",
    "allOf",
    "anyOf",
    "oneOf",
    "if",
    "then",
    "else",
    "$ref",
    "$dynamicRef",
    "dependentSchemas",
    "unevaluatedProperties",
    "unevaluatedItems",
];

/// `anyOf`/`oneOf` whose branches are all `{ const: <primitive> }`: an enum, because distinct values make
/// `oneOf` the same test.
fn const_union(branches: &[Value], exactly_one: bool) -> Option<Check> {
    let mut values = Vec::with_capacity(branches.len());
    for branch in branches {
        let schema = JsonSchema::from(branch);
        if !matches!(schema, JsonSchema::Object(_)) || !schema.has("const") {
            return None;
        }
        for (key, _) in schema.keywords() {
            if &**key != "const" && !NEUTRAL_KEYWORDS.contains(&&**key) {
                return None;
            }
        }
        let constant = schema.get("const").cloned().unwrap_or(Value::Null);
        if matches!(constant, Value::Object(_) | Value::Array(_)) {
            return None;
        }
        if exactly_one
            && values
                .iter()
                .any(|value| crate::value::deep_equal(value, &constant))
        {
            return None;
        }
        values.push(constant);
    }
    Some(enum_check(values))
}

/// The tag of a tagged-union branch: a primitive `const` on a required property of an object schema.
fn tag_of(branch: &JsonSchema, key: &str) -> Option<Value> {
    if branch.get("type").and_then(Value::as_str_value) != Some("object") {
        return None;
    }
    let required = match branch.get("required")? {
        Value::Array(items) => items,
        _ => return None,
    };
    if !required.iter().any(|name| name.as_str_value() == Some(key)) {
        return None;
    }
    let properties = branch.get("properties").and_then(as_object)?;
    let tag = JsonSchema::from(properties.get(key)?);
    if !tag.has("const") {
        return None;
    }
    let constant = tag.get("const")?.clone();
    if matches!(constant, Value::Object(_) | Value::Array(_)) {
        return None;
    }
    Some(constant)
}

/// A number keyword's value: a number, or a bigint (TypeBox's `Type.BigInt` bounds).
fn bound(value: Option<&Value>) -> Option<NumberValue> {
    match value? {
        Value::Number(number) => Some(NumberValue::Number(*number)),
        Value::BigInt(bigint) => Some(NumberValue::BigInt((**bigint).clone())),
        _ => None,
    }
}

/// A non-negative integer keyword, as a length or a count.
fn usize_of(node: &JsonSchema, keyword: &str) -> Option<usize> {
    let Value::Number(number) = node.get(keyword)? else {
        return None;
    };
    if *number < 0.0 || number.fract() != 0.0 {
        return None;
    }
    Some(*number as usize)
}

fn entries(value: Option<&Value>) -> Vec<(Rc<str>, Value)> {
    match value {
        Some(Value::Object(object)) => object
            .iter()
            .map(|(key, value)| (Rc::clone(key), value.clone()))
            .collect(),
        _ => Vec::new(),
    }
}

/// A stable identity for a schema object, shared with the resolver's own map.
fn node_key(schema: &JsonSchema) -> usize {
    match schema {
        JsonSchema::Object(object) => Rc::as_ptr(object) as usize,
        JsonSchema::True => usize::MAX,
        JsonSchema::False => usize::MAX - 1,
        JsonSchema::NotASchema(_) => usize::MAX - 2,
    }
}

/// The compiled form of a `pattern` source, which `explain.rs` also needs to report the match.
pub fn pattern(source: &str) -> Rc<Regex> {
    shared_regex(source)
}

thread_local! {
    /// Compiled patterns by source.
    ///
    /// Tool schemas repeat a few patterns many times and a pattern is expensive to compile. The original
    /// holds its `RegExp`s weakly so a dropped schema drops its patterns; Rust has no weak cache without
    /// a dependency, so a pattern here lives for the process. A schema set is finite and a tool schema
    /// has a handful of patterns, so the difference is bounded by what a program compiled.
    static PATTERNS: RefCell<HashMap<String, Rc<Regex>>> = RefCell::new(HashMap::new());
}

/// The regular expression of a `pattern` source, shared by source.
///
/// A source V8 rejects cannot be checked. The original would throw from `new RegExp` while compiling,
/// which fails the compile; a check cannot, so it gets a pattern that matches nothing, which rejects
/// every string at that place. That is the closest a check can come, and it is why
/// `format: "regex"` exists for a schema that wants to validate patterns as data.
fn shared_regex(source: &str) -> Rc<Regex> {
    PATTERNS.with(|patterns| {
        if let Some(regex) = patterns.borrow().get(source) {
            return Rc::clone(regex);
        }
        let regex =
            Rc::new(Regex::new(source).unwrap_or_else(|_| {
                Regex::new("(?!)").expect("the never-matching pattern compiles")
            }));
        patterns
            .borrow_mut()
            .insert(source.to_string(), Rc::clone(&regex));
        regex
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pattern_is_shared_by_source() {
        let a = shared_regex("^a+$");
        let b = shared_regex("^a+$");
        assert!(Rc::ptr_eq(&a, &b));
    }
}
