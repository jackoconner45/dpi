// A message as data: a message's namespace, key and parameters, which each client renders in its own
// language (design §23).
//
// Declared below the data layer because a contract holds messages too: a flag's label is one, and a denial
// carries one. The message itself is plain data that crosses links; the check of a value plugin code hands
// Chord is [`is_message_data`], which the declaration and a denial use.

use std::rc::Rc;

use dpi_schema::Value as JsonValue;

use crate::contracts::schema::{Schema, arr, bool, nul, num, obj, str, union};

/// A parameter of a message as data: plain JSON, so it crosses links. A date is an ISO string or a number.
pub type MessageParam = JsonValue;

/// A message as data: its namespace, its key and its parameters.
#[derive(Clone, Debug, PartialEq)]
// A parameter is plain JSON, whose numbers are not `Eq`; two messages are equal when their JSON is.
#[allow(clippy::derive_partial_eq_without_eq)]
pub struct MessageData {
    /// The namespace, a name like a type's.
    pub namespace: String,
    /// The key within the namespace.
    pub key: String,
    /// The parameters, in order.
    pub params: Vec<MessageParam>,
}

impl MessageData {
    /// A message with its parameters.
    pub fn new(
        namespace: impl Into<String>,
        key: impl Into<String>,
        params: Vec<MessageParam>,
    ) -> MessageData {
        MessageData {
            namespace: namespace.into(),
            key: key.into(),
            params,
        }
    }

    /// The message as JSON: `{ namespace, key, params }`.
    pub fn to_json(&self) -> JsonValue {
        JsonValue::object([
            (
                Rc::from("namespace"),
                JsonValue::string(self.namespace.as_str()),
            ),
            (Rc::from("key"), JsonValue::string(self.key.as_str())),
            (Rc::from("params"), JsonValue::array(self.params.clone())),
        ])
    }

    /// A message from its JSON form, when it is one.
    pub fn from_json(value: &JsonValue) -> Option<MessageData> {
        if !is_message_data(value) {
            return None;
        }
        let object = crate::json::as_object(value)?;
        let namespace = object.get("namespace")?.as_str()?.to_string();
        let key = object.get("key")?.as_str()?.to_string();
        let params = object.get("params")?.items().to_vec();
        Some(MessageData {
            namespace,
            key,
            params,
        })
    }
}

/// The schema of a message as data, for contract members (`notice: union([MessageSchema, nul()])`).
///
/// The original declares it once at module load with the builders; this is the same schema, built on each
/// call, because a schema is cheap and a contract declares its members once.
pub fn message_schema() -> Schema {
    obj([
        ("namespace", str()),
        ("key", str()),
        (
            "params",
            arr(
                union(vec![
                    str(),
                    num(),
                    bool(),
                    nul(),
                    crate::contracts::schema::num_bounds(crate::contracts::schema::Bounds {
                        min: None,
                        max: None,
                    }),
                ]),
                crate::contracts::schema::Bounds::new(),
            ),
        ),
    ])
}

/// Whether `value` is a message as data, as the message schema checks it, and stricter: its fields are its
/// own data, and each parameter is a string, a number that is finite, a boolean or null.
///
/// A trust boundary: for a value plugin code hands Chord, unchecked by types (a flag's label, a denial's
/// message). Shape first: a plain object of exactly three fields, then the parameters.
pub fn is_message_data(value: &JsonValue) -> bool {
    let JsonValue::Object(object) = value else {
        return false;
    };
    if object.len() != 3 {
        return false;
    }
    let namespace = object.get("namespace");
    let key = object.get("key");
    let params = object.get("params");
    if !matches!(namespace, Some(JsonValue::String(_)))
        || !matches!(key, Some(JsonValue::String(_)))
    {
        return false;
    }
    let Some(JsonValue::Array(items)) = params else {
        return false;
    };
    items.iter().all(|param| match param {
        JsonValue::Null | JsonValue::String(_) | JsonValue::Bool(_) => true,
        JsonValue::Number(number) => number.is_finite(),
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_is_three_fields_and_json_parameters() {
        let message = MessageData::new(
            "notes",
            "saved",
            vec![JsonValue::string("Title"), JsonValue::number(3.0)],
        );
        assert!(is_message_data(&message.to_json()));
        assert_eq!(MessageData::from_json(&message.to_json()), Some(message));
    }

    #[test]
    fn a_value_that_is_not_a_message_is_refused_unread() {
        assert!(!is_message_data(&JsonValue::string("x")));
        assert!(!is_message_data(&JsonValue::array([JsonValue::string(
            "x"
        )])));
        let two = JsonValue::object([
            ("namespace", JsonValue::string("n")),
            ("key", JsonValue::string("k")),
        ]);
        assert!(!is_message_data(&two));
        let nested = JsonValue::object([
            ("namespace", JsonValue::string("n")),
            ("key", JsonValue::string("k")),
            (
                "params",
                JsonValue::array([JsonValue::object(Vec::<(Rc<str>, JsonValue)>::new())]),
            ),
        ]);
        assert!(!is_message_data(&nested));
        let infinite = JsonValue::object([
            ("namespace", JsonValue::string("n")),
            ("key", JsonValue::string("k")),
            ("params", JsonValue::array([JsonValue::Number(f64::NAN)])),
        ]);
        assert!(!is_message_data(&infinite));
    }

    #[test]
    fn the_message_schema_accepts_a_message_and_refuses_another_shape() {
        let schema = message_schema();
        let snapshot =
            crate::contracts::snapshot::snapshot_schema(&schema.value(), "MessageSchema").unwrap();
        let validator = snapshot.validator(&crate::context::background_context());
        let message = MessageData::new("n", "k", vec![JsonValue::Bool(true)]).to_json();
        assert!(validator.check(&message));
        let missing_params = JsonValue::object([
            ("namespace", JsonValue::string("n")),
            ("key", JsonValue::string("k")),
        ]);
        assert!(!validator.check(&missing_params));
    }
}
