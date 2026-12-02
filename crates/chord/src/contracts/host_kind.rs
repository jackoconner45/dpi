// Host kinds and addresses: a kind of addressable host with params like a contract's, and the address of
// one host of a kind, which a remote contract's `hostAddress` computes from its params (design §3).
//
// An address is `{ kind, params, key }`, and the key is built like an identity key: the kind's name and
// each field value in declared order, escaped, joined with `|`. Two addresses are equal when their keys
// are, which is why routing is by key and a relay never needs the contract.
//
// A host kind also has to turn a stored key back into an address (a host-keyed document's key, a
// `host(...)` cell), and to check a value a plugin handed in against its fields *without* trusting the
// value's own `key` (design §9, "The canonical key"). [`HostKind::key_of`] is that check.

use std::collections::HashMap;
use std::rc::Rc;

use dpi_schema::Value as JsonValue;

use crate::contracts::DeclarationError;
use crate::contracts::names::check_name;
use crate::contracts::params::ParamsData;
use crate::contracts::schema::Schema;
use crate::data::params::{join_key, split_key};

/// One host of a kind: the kind's name, its params, and its key (`session|S1`).
///
/// Two addresses are equal when their keys are (design §3), which is why `key` is the field equality reads:
/// the params are plain JSON, which `Eq` cannot hold because of its numbers.
#[derive(Clone, Debug)]
pub struct Address {
    /// The kind's name.
    pub kind: String,
    /// The params, as the caller gave them.
    pub params: JsonValue,
    /// The key: the kind and each field value, escaped and joined.
    pub key: String,
}

impl PartialEq for Address {
    /// Two addresses are equal when their keys are.
    fn eq(&self, other: &Address) -> bool {
        self.key == other.key
    }
}

impl Eq for Address {}

impl Address {
    /// The address as JSON: `{ kind, params, key }`, which is how a hold carries it.
    pub fn to_json(&self) -> JsonValue {
        JsonValue::object([
            (Rc::from("kind"), JsonValue::string(self.kind.as_str())),
            (Rc::from("params"), self.params.clone()),
            (Rc::from("key"), JsonValue::string(self.key.as_str())),
        ])
    }

    /// An address from its wire form; the key is checked against the kind's name and fields later, where
    /// the kind is known (`HostKind::key_of`).
    pub fn from_json(value: &JsonValue) -> Option<Address> {
        let object = crate::json::as_object(value)?;
        let kind = object.get("kind")?.as_str()?.to_string();
        let key = object.get("key")?.as_str()?.to_string();
        let params = object.get("params")?.clone();
        Some(Address { kind, params, key })
    }
}

/// One params field as an address key holds it: its name, its type and, for `oneOf(...)`, its literals.
#[derive(Clone, Debug)]
pub struct KeyField {
    /// The field's name.
    pub name: String,
    /// The type a value must have.
    pub kind: FieldKind,
    /// The literals a `oneOf(...)` field allows.
    pub literals: Option<Rc<Vec<String>>>,
}

/// What a params field's values are, as a key holds them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldKind {
    /// A string.
    String,
    /// An integer.
    Integer,
    /// A boolean.
    Boolean,
}

/// A kind of addressable host: its name, its params, and the fields a key holds.
#[derive(Clone)]
pub struct HostKind {
    /// The kind's name.
    pub kind: String,
    params: Rc<ParamsData>,
    fields: Rc<Vec<KeyField>>,
}

impl HostKind {
    /// Declares a host kind. Its params follow the params policy of contracts: a flat record of required
    /// `str()`, `int()`, `bool()` and `oneOf(...)`.
    ///
    /// `client` is reserved: it is the kind of a host without an address in store names.
    pub fn declare(
        name: &str,
        params: Vec<(String, Schema)>,
    ) -> Result<HostKind, DeclarationError> {
        check_name(name, "A host kind's name")?;
        if name == "client" {
            return Err(DeclarationError::new(
                "A host kind's name \"client\" is reserved for hosts without an address",
            ));
        }
        let data = ParamsData::read(params, &format!("{name}.params"))?;
        let fields = fields_of(&data);
        Ok(HostKind {
            kind: name.to_string(),
            params: Rc::new(data),
            fields: Rc::new(fields),
        })
    }

    /// The params of this kind.
    pub fn params(&self) -> &ParamsData {
        &self.params
    }

    /// Makes the address of `values`, which are not checked here: an address's params are checked where it
    /// is routed (design §3).
    pub fn address(&self, values: &JsonValue) -> Address {
        address_key(&self.kind, &self.params, values)
    }

    /// The key of `value` when it is an address of this kind, `None` when it does not fit.
    ///
    /// A trust boundary: a value a plugin handed in (a host-keyed document's key, a `host(...)` cell). It
    /// must be an object of this kind whose `params` hold exactly the kind's fields, each of its type; the
    /// key is computed from the params, never taken from the value's own key.
    pub fn key_of(&self, value: &JsonValue) -> Option<String> {
        let object = crate::json::as_object(value)?;
        let kind = object.get("kind")?.as_str()?;
        if kind != self.kind {
            return None;
        }
        let params = object.get("params")?;
        let values = crate::json::as_object(params)?;
        if values.len() != self.fields.len() {
            return None;
        }
        for field in self.fields.iter() {
            let each = values.get(&field.name)?;
            let fits = match field.kind {
                FieldKind::Integer => {
                    matches!(each, JsonValue::Number(number) if number.fract() == 0.0 && number.is_finite())
                }
                FieldKind::Boolean => matches!(each, JsonValue::Bool(_)),
                FieldKind::String => match each {
                    JsonValue::String(text) => field.literals.as_ref().is_none_or(|literals| {
                        literals
                            .iter()
                            .any(|literal| literal.as_str() == text.as_ref())
                    }),
                    _ => false,
                },
            };
            if !fits {
                return None;
            }
        }
        Some(address_key(&self.kind, &self.params, params).key)
    }

    /// The address of this kind whose key is `key`: the escaped parts split, `int()` fields as numbers,
    /// `bool()` fields as booleans.
    ///
    /// `Err` when the key is of another kind or has another number of parts.
    pub fn address_of_key(&self, key: &str) -> Result<Address, DeclarationError> {
        let parts = split_key(key);
        let (name, values) = parts
            .split_first()
            .expect("split_key always yields one part");
        if name != &self.kind || values.len() != self.fields.len() {
            return Err(DeclarationError::new(format!(
                "{}: not an address key of {}",
                dpi_schema::json::stringify(&JsonValue::string(key)),
                self.kind
            )));
        }
        let mut params: Vec<(Rc<str>, JsonValue)> = Vec::with_capacity(values.len());
        for (field, part) in self.fields.iter().zip(values.iter()) {
            let value = match field.kind {
                FieldKind::Integer => JsonValue::number(part.parse::<f64>().unwrap_or(0.0)),
                FieldKind::Boolean => JsonValue::Bool(part == "true"),
                FieldKind::String => JsonValue::string(part.as_str()),
            };
            params.push((Rc::from(field.name.as_str()), value));
        }
        Ok(Address {
            kind: self.kind.clone(),
            params: JsonValue::object(params),
            key: key.to_string(),
        })
    }
}

impl std::fmt::Debug for HostKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostKind")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

/// The kind's name of an address key: its first part (kind names never hold `|` or a backslash).
pub fn kind_of_key(key: &str) -> &str {
    match key.find('|') {
        Some(end) => &key[..end],
        None => key,
    }
}

/// An address's key: the kind's name and each field value in declared order, joined.
///
/// `String(value)` writes a string as it is and a number or boolean in its text, which is what the original
/// joins.
pub fn address_key(kind: &str, params: &ParamsData, values: &JsonValue) -> Address {
    let parts: Vec<String> = std::iter::once(kind.to_string())
        .chain(params.fields.iter().map(|field| match values.get(field) {
            Some(JsonValue::String(text)) => (**text).to_string(),
            Some(other) => dpi_schema::jsnum::value_to_string(other),
            None => "undefined".to_string(),
        }))
        .collect();
    Address {
        kind: kind.to_string(),
        params: values.clone(),
        key: join_key(&parts),
    }
}

/// The fields of declared params as keys hold them.
fn fields_of(data: &ParamsData) -> Vec<KeyField> {
    data.fields
        .iter()
        .zip(normal_fields(&data.normal))
        .map(|(name, node)| {
            let (kind, literals) = match node.get("anyOf") {
                Some(JsonValue::Array(branches)) => {
                    let literals: Vec<String> = branches
                        .iter()
                        .filter_map(|branch| branch.get("const").and_then(JsonValue::as_str))
                        .map(str::to_string)
                        .collect();
                    (FieldKind::String, Some(Rc::new(literals)))
                }
                _ => match node.get("type").and_then(JsonValue::as_str) {
                    Some("integer") => (FieldKind::Integer, None),
                    Some("boolean") => (FieldKind::Boolean, None),
                    _ => (FieldKind::String, None),
                },
            };
            KeyField {
                name: name.clone(),
                kind,
                literals,
            }
        })
        .collect()
}

fn normal_fields(normal: &JsonValue) -> Vec<&JsonValue> {
    normal
        .items()
        .iter()
        .filter_map(|pair| pair.items().get(1))
        .collect()
}

/// The kinds declared in a process, keyed by their name: what `key_of` and `address_of_key` need when a
/// stored key names a kind.
///
/// The original keys a `WeakMap` by the declared function object; here a kind is a value, so the map is by
/// name. A declaration is per process and a name is unique by the declaration check in `remote`, so a
/// name is one kind.
pub fn declared_kinds() -> HashMap<String, HostKind> {
    KINDS.with(|kinds| kinds.borrow().clone())
}

thread_local! {
    static KINDS: std::cell::RefCell<HashMap<String, HostKind>> = std::cell::RefCell::new(HashMap::new());
}

/// Records a declared kind so a stored key can be turned back into an address.
pub fn register_kind(kind: &HostKind) {
    KINDS.with(|kinds| {
        kinds.borrow_mut().insert(kind.kind.clone(), kind.clone());
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::schema::{int, one_of, str};

    fn session() -> HostKind {
        HostKind::declare(
            "session",
            vec![("id".to_string(), str()), ("shard".to_string(), int())],
        )
        .unwrap()
    }

    #[test]
    fn an_address_key_is_the_kind_and_its_fields_in_order() {
        let kind = session();
        let address = kind.address(&JsonValue::object([
            ("id", JsonValue::string("S1")),
            ("shard", JsonValue::number(2.0)),
        ]));
        assert_eq!(address.key, "session|S1|2");
        assert_eq!(kind_of_key(&address.key), "session");
    }

    #[test]
    fn a_key_turns_back_into_an_address_with_typed_fields() {
        let kind = session();
        let address = kind.address_of_key("session|S1|2").unwrap();
        assert_eq!(
            address.params,
            JsonValue::object([
                ("id", JsonValue::string("S1")),
                ("shard", JsonValue::number(2.0)),
            ])
        );
        assert!(kind.address_of_key("other|S1|2").is_err());
        assert!(kind.address_of_key("session|S1").is_err());
    }

    #[test]
    fn a_key_of_a_value_a_plugin_handed_in_is_computed_from_its_params() {
        let kind = session();
        let forged = JsonValue::object([
            ("kind", JsonValue::string("session")),
            (
                "params",
                JsonValue::object([
                    ("id", JsonValue::string("S1")),
                    ("shard", JsonValue::number(2.0)),
                ]),
            ),
            ("key", JsonValue::string("session|S9|9")),
        ]);
        assert_eq!(kind.key_of(&forged).as_deref(), Some("session|S1|2"));
        // A wrong field type, a missing field and an extra one do not fit.
        let wrong_type = JsonValue::object([
            ("kind", JsonValue::string("session")),
            (
                "params",
                JsonValue::object([
                    ("id", JsonValue::number(1.0)),
                    ("shard", JsonValue::number(2.0)),
                ]),
            ),
        ]);
        assert_eq!(kind.key_of(&wrong_type), None);
        let extra = JsonValue::object([
            ("kind", JsonValue::string("session")),
            (
                "params",
                JsonValue::object([
                    ("id", JsonValue::string("S1")),
                    ("shard", JsonValue::number(2.0)),
                    ("more", JsonValue::Bool(true)),
                ]),
            ),
        ]);
        assert_eq!(kind.key_of(&extra), None);
    }

    #[test]
    fn a_literal_union_field_accepts_only_its_literals() {
        let kind =
            HostKind::declare("region", vec![("name".to_string(), one_of(["eu", "us"]))]).unwrap();
        let fits = JsonValue::object([
            ("kind", JsonValue::string("region")),
            (
                "params",
                JsonValue::object([("name", JsonValue::string("eu"))]),
            ),
        ]);
        assert_eq!(kind.key_of(&fits).as_deref(), Some("region|eu"));
        let misses = JsonValue::object([
            ("kind", JsonValue::string("region")),
            (
                "params",
                JsonValue::object([("name", JsonValue::string("ap"))]),
            ),
        ]);
        assert_eq!(kind.key_of(&misses), None);
    }

    #[test]
    fn client_is_reserved() {
        assert!(HostKind::declare("client", Vec::new()).is_err());
        assert!(HostKind::declare("Server", Vec::new()).is_err());
    }
}
