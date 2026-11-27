// Reference resolution of one compile: schema resources, anchors and JSON Pointers over the root schema
// and the registered documents. A resolver lives while its validator does, because `errors()` resolves
// references again.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crate::schema::JsonSchema;
use crate::value::{Object, Value};

/// The base URI of a root schema without `$id`; relative references resolve against it.
pub const DEFAULT_BASE: &str = "https://json-schema.invalid/root.json";

/// A schema and the base URI its references resolve against.
#[derive(Clone, Debug)]
pub struct Resolved {
    /// The schema the reference names.
    pub node: JsonSchema,
    /// The base URI it is compiled under.
    pub base: String,
}

/// A reference that names nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnresolvedRef(pub String);

impl std::fmt::Display for UnresolvedRef {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Unresolved $ref {}", self.0)
    }
}

impl std::error::Error for UnresolvedRef {}

/// Resolves references in the root schema and the registered documents.
///
/// The document is indexed on the first reference or the first `$id` a walker meets, so a schema with
/// neither is never walked for identifiers - the same laziness the original has, and the reason
/// compiling a plain schema does not pay for `$ref` support.
pub struct Resolver {
    /// The draft whose semantics apply.
    pub draft: crate::compiler::Draft,
    /// The base URI the root schema is walked from; walkers apply the root's own `$id` through `base_for`.
    pub root_base: &'static str,
    /// Schema object to the base URI it was indexed under.
    pub base_of: RefCell<HashMap<usize, String>>,
    /// URI (with a `#name` fragment) of every `$dynamicAnchor`, to its schema.
    pub dynamic_anchors: RefCell<HashMap<String, JsonSchema>>,
    root: JsonSchema,
    schemas: Vec<(String, JsonSchema)>,
    /// The references that named nothing and resolved to `false` (with `unresolvedRefs: "reject"`).
    reject_unresolved: bool,
    /// Documents registered by URI, loaded the first time a reference names one.
    registry: RefCell<HashMap<String, JsonSchema>>,
    /// Whether a `$ref` which names nothing resolves to `false` instead of failing the compile.
    unresolved: RefCell<HashSet<String>>,
    resources: RefCell<HashMap<String, JsonSchema>>,
    anchors: RefCell<HashMap<String, JsonSchema>>,
    indexed: Cell<bool>,
}

impl Resolver {
    /// A resolver over `root`, with documents registered by URI.
    pub fn new(
        root: JsonSchema,
        draft: crate::compiler::Draft,
        schemas: Vec<(String, JsonSchema)>,
        reject_unresolved: bool,
    ) -> Resolver {
        Resolver {
            draft,
            root_base: DEFAULT_BASE,
            base_of: RefCell::new(HashMap::new()),
            dynamic_anchors: RefCell::new(HashMap::new()),
            root,
            schemas,
            reject_unresolved,
            registry: RefCell::new(HashMap::new()),
            unresolved: RefCell::new(HashSet::new()),
            resources: RefCell::new(HashMap::new()),
            anchors: RefCell::new(HashMap::new()),
            indexed: Cell::new(false),
        }
    }

    /// The base URI of `node`, whose parent has `base`: its `$id` changes it, unless draft 7 makes the
    /// `$id` inert (a sibling `$ref`, or a `#`-fragment id).
    pub fn base_for(&self, node: &JsonSchema, base: &str) -> String {
        let key = node_key(node);
        if let Some(indexed) = self.base_of.borrow().get(&key) {
            return indexed.clone();
        }
        let Some(id) = node.get("$id").and_then(Value::as_str_value) else {
            return base.to_string();
        };
        // Index before applying an `$id`: a caller's `base` may already include it, and the index
        // applies it once.
        if !self.indexed.get() {
            self.ensure_indexed();
            if let Some(indexed) = self.base_of.borrow().get(&key) {
                return indexed.clone();
            }
        }
        if self.draft == crate::compiler::Draft::Seven && (node.has("$ref") || id.starts_with('#'))
        {
            return base.to_string();
        }
        document_of(&resolve_uri(id, base)).to_string()
    }

    /// Indexes the root schema and the registered documents' URIs (once).
    pub fn ensure_indexed(&self) {
        if self.indexed.get() {
            return;
        }
        self.indexed.set(true);
        let mut registry = Vec::new();
        for (uri, schema) in &self.schemas {
            registry.push((
                document_of(&resolve_uri(uri, DEFAULT_BASE)).to_string(),
                schema.clone(),
            ));
        }
        self.resources
            .borrow_mut()
            .insert(DEFAULT_BASE.to_string(), self.root.clone());
        self.index(&self.root, DEFAULT_BASE);
        // Documents are only loaded once a reference names them, but indexing a registered document
        // eagerly would walk schemas no reference reaches, so they stay in the registry.
        for (uri, schema) in registry {
            if self.resources.borrow().contains_key(&uri) {
                self.index(&schema, &uri);
            } else {
                self.registry.borrow_mut().insert(uri, schema);
            }
        }
    }

    /// The schema a reference names, with the base URI it compiles under.
    ///
    /// `Err` if it names nothing, or, with `unresolvedRefs: "reject"`, `Ok(false)` - the schema no value
    /// passes - plus the reference recorded as unresolved.
    pub fn resolve(&self, reference: &str, base: &str) -> Result<Resolved, UnresolvedRef> {
        self.ensure_indexed();
        match self.find(reference, base) {
            Ok(resolved) => Ok(resolved),
            Err(error) => {
                if self.reject_unresolved {
                    self.unresolved
                        .borrow_mut()
                        .insert(resolve_uri(reference, base));
                    Ok(Resolved {
                        node: JsonSchema::False,
                        base: base.to_string(),
                    })
                } else {
                    Err(error)
                }
            }
        }
    }

    /// Whether `reference`, from `base`, named nothing and resolved to `false`.
    pub fn is_unresolved(&self, reference: &str, base: &str) -> bool {
        self.unresolved
            .borrow()
            .contains(&resolve_uri(reference, base))
    }

    /// Whether `node` is the root of the schema resource at `base`.
    pub fn is_resource(&self, node: &JsonSchema, base: &str) -> bool {
        self.ensure_indexed();
        self.resources
            .borrow()
            .get(base)
            .is_some_and(|resource| node_key(resource) == node_key(node))
    }

    fn find(&self, reference: &str, base: &str) -> Result<Resolved, UnresolvedRef> {
        let uri = resolve_uri(reference, base);
        let document = document_of(&uri);
        let fragment = if uri.len() > document.len() {
            decode_uri_component(&uri[document.len() + 1..])
        } else {
            String::new()
        };
        let known = self.resources.borrow().get(document).cloned();
        let root = match known {
            Some(root) => root,
            None => self
                .load(document)
                .ok_or_else(|| UnresolvedRef(reference.to_string()))?,
        };
        if fragment.is_empty() {
            return Ok(Resolved {
                node: root,
                base: document.to_string(),
            });
        }
        if fragment.starts_with('/') {
            return self.pointer(&root, document, &fragment, reference);
        }
        let key = format!("{document}#{fragment}");
        let target = self.anchors.borrow().get(&key).cloned();
        match target {
            Some(target) => {
                let base = self
                    .base_of
                    .borrow()
                    .get(&node_key(&target))
                    .cloned()
                    .unwrap_or_else(|| document.to_string());
                Ok(Resolved { node: target, base })
            }
            None => Err(UnresolvedRef(reference.to_string())),
        }
    }

    fn load(&self, document: &str) -> Option<JsonSchema> {
        let schema = self.registry.borrow().get(document).cloned()?;
        // Registered documents are indexed on first use, so a schema that no reference reaches is never
        // walked.
        self.resources
            .borrow_mut()
            .insert(document.to_string(), schema.clone());
        self.index(&schema, document);
        Some(schema)
    }

    // Walks only keywords that hold subschemas: an `$id` inside `enum`, `const` or an unknown keyword
    // names nothing.
    fn index(&self, node: &JsonSchema, base: &str) {
        let Some(_) = node.object() else {
            return;
        };
        let key = node_key(node);
        if self.base_of.borrow().contains_key(&key) {
            return;
        }
        let mut base = base.to_string();
        // In draft 7 a `$ref` makes every sibling keyword, `$id` included, inert.
        let ref_only = self.draft == crate::compiler::Draft::Seven && node.has("$ref");
        if !ref_only {
            if let Some(id) = node.get("$id").and_then(Value::as_str_value) {
                if self.draft == crate::compiler::Draft::Seven && id.starts_with('#') {
                    self.anchors
                        .borrow_mut()
                        .insert(format!("{}{}", document_of(&base), id), node.clone());
                } else {
                    let uri = resolve_uri(id, &base);
                    base = document_of(&uri).to_string();
                    self.resources
                        .borrow_mut()
                        .insert(base.clone(), node.clone());
                    if uri.len() > base.len() + 1 {
                        self.anchors.borrow_mut().insert(uri, node.clone());
                    }
                }
            }
        }
        self.base_of.borrow_mut().insert(key, base.clone());
        if ref_only {
            return;
        }
        if self.draft != crate::compiler::Draft::Seven {
            if let Some(anchor) = node.get("$anchor").and_then(Value::as_str_value) {
                self.anchors
                    .borrow_mut()
                    .insert(format!("{base}#{anchor}"), node.clone());
            }
            if let Some(anchor) = node.get("$dynamicAnchor").and_then(Value::as_str_value) {
                let key = format!("{base}#{anchor}");
                self.anchors.borrow_mut().insert(key.clone(), node.clone());
                self.dynamic_anchors.borrow_mut().insert(key, node.clone());
            }
        }
        for keyword in SCHEMA_KEYWORDS {
            if let Some(child) = node.get(keyword) {
                self.index_child(child, &base);
            }
        }
        for keyword in MAP_KEYWORDS {
            if let Some(Value::Object(map)) = node.get(keyword) {
                for (_, child) in map.iter() {
                    self.index_child(child, &base);
                }
            }
        }
        for keyword in ARRAY_KEYWORDS {
            if let Some(Value::Array(list)) = node.get(keyword) {
                for child in list.iter() {
                    self.index_child(child, &base);
                }
            }
        }
    }

    fn index_child(&self, child: &Value, base: &str) {
        if let Value::Object(_) | Value::Bool(_) = child {
            self.index(&JsonSchema::from(child), base);
        }
    }

    fn pointer(
        &self,
        root: &JsonSchema,
        base: &str,
        fragment: &str,
        reference: &str,
    ) -> Result<Resolved, UnresolvedRef> {
        let mut node = root.as_value();
        let mut base = base.to_string();
        for raw in fragment.split('/').skip(1) {
            let key = raw.replace("~1", "/").replace("~0", "~");
            // A token is a key of an object or an index into an array; a pointer may address either,
            // which is how `#/prefixItems/0` names a subschema.
            let next = match &node {
                Value::Object(object) => object.get(&key).cloned(),
                Value::Array(items) => key
                    .parse::<usize>()
                    .ok()
                    .and_then(|index| items.get(index).cloned()),
                _ => None,
            };
            node = next.ok_or_else(|| UnresolvedRef(reference.to_string()))?;
            if let Value::Object(object) = &node {
                let schema = JsonSchema::Object(Rc::clone(object));
                if let Some(indexed) = self.base_of.borrow().get(&node_key(&schema)) {
                    base = indexed.clone();
                }
            }
        }
        Ok(Resolved {
            node: JsonSchema::from_value(node),
            base,
        })
    }
}

const SCHEMA_KEYWORDS: [&str; 13] = [
    "additionalProperties",
    "propertyNames",
    "contains",
    "not",
    "if",
    "then",
    "else",
    "unevaluatedProperties",
    "unevaluatedItems",
    "additionalItems",
    "contentSchema",
    "items",
    "definitions",
];

const MAP_KEYWORDS: [&str; 6] = [
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
    "dependencies",
];

const ARRAY_KEYWORDS: [&str; 5] = ["allOf", "anyOf", "oneOf", "prefixItems", "items"];

/// A stable identity for a schema object: its allocation address.
///
/// The original keys its caches by object identity, which JavaScript gives for free. A schema here is an
/// `Rc<Object>` that lives as long as the schema it belongs to, so the pointer is stable for the compile
/// and is the same key for two nodes only when they are the same node - which is what `$ref` resolution
/// and recursion detection need.
fn node_key(schema: &JsonSchema) -> usize {
    match schema {
        JsonSchema::Object(object) => Rc::as_ptr(object) as usize,
        JsonSchema::True => usize::MAX,
        JsonSchema::False => usize::MAX - 1,
        JsonSchema::NotASchema(_) => usize::MAX - 2,
    }
}

/// `ref` resolved against `base`. A base a URL parser rejects, such as a URN, takes a fragment-only
/// reference, which is what the original falls back to.
pub fn resolve_uri(reference: &str, base: &str) -> String {
    match crate::url::resolve(reference, base) {
        Some(uri) => uri,
        None => {
            if reference.starts_with('#') {
                format!("{}{}", document_of(base), reference)
            } else {
                reference.to_string()
            }
        }
    }
}

/// `uri` without its fragment.
pub fn document_of(uri: &str) -> &str {
    match uri.find('#') {
        Some(index) => &uri[..index],
        None => uri,
    }
}

/// `decodeURIComponent`.
fn decode_uri_component(text: &str) -> String {
    crate::url::decode_uri_component(text)
}

/// The `Object` of a value, for a caller that needs the raw node.
pub fn as_object(value: &Value) -> Option<&Object> {
    match value {
        Value::Object(object) => Some(object),
        _ => None,
    }
}
