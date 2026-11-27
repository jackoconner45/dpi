// Redacted provider/runtime diagnostics attached to a failed or recovered assistant message.
//
// `utils/diagnostics.ts` builds these from a thrown value: the error's name, message, stack and a
// string-or-number `code`, plus an adapter-owned `details` object. They are written into the
// session record, so they are data here.

use serde::{Deserialize, Serialize};

use crate::extra::Extra;
use crate::js_number::JsNumber;
use crate::json::{JsonObject, JsonValue};

/// One diagnostic entry: what went wrong, when, and the adapter's own context.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantMessageDiagnostic {
    /// Adapter-defined category, e.g. a retry or fallback reason.
    #[serde(rename = "type")]
    pub kind: String,
    /// Unix timestamp in milliseconds.
    pub timestamp: JsNumber,
    /// The error, for entries that recorded one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<DiagnosticErrorInfo>,
    /// Adapter-owned context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<JsonObject>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// A captured error.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticErrorInfo {
    /// The error's class name, absent when the value thrown was not an `Error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The message. Required even when the thrown value was not an `Error`: the original stores
    /// `String(value)` in that case, or the class name when the message was empty.
    pub message: String,
    /// The stack, when the value was an `Error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
    /// A machine-readable code when the error carried a string or number one.
    ///
    /// `string | number` in the original. [`DiagnosticCode`] keeps which one it was, because a code
    /// such as `"E1234"` must not become a number and `404` must not become a string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<DiagnosticCode>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `DiagnosticErrorInfo.code`: `string | number`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DiagnosticCode {
    /// A numeric code, e.g. an HTTP status.
    Number(JsNumber),
    /// A symbolic code, e.g. `"ETIMEDOUT"`.
    Text(String),
}

impl From<JsonValue> for DiagnosticCode {
    fn from(value: JsonValue) -> Self {
        match value {
            JsonValue::Number(number) => Self::Number(number),
            other => Self::Text(other.to_json_text()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_numeric_code_stays_a_number() {
        let diagnostic = AssistantMessageDiagnostic {
            kind: "retry".to_string(),
            timestamp: JsNumber::new(1.0),
            error: Some(DiagnosticErrorInfo {
                name: Some("Error".to_string()),
                message: "boom".to_string(),
                stack: None,
                code: Some(DiagnosticCode::Number(JsNumber::new(503.0))),
                extra: Extra::new(),
            }),
            details: None,
            extra: Extra::new(),
        };
        assert_eq!(
            serde_json::to_string(&diagnostic).unwrap(),
            r#"{"type":"retry","timestamp":1,"error":{"name":"Error","message":"boom","code":503}}"#
        );
    }

    #[test]
    fn a_symbolic_code_stays_a_string() {
        let code: DiagnosticCode = serde_json::from_str(r#""ETIMEDOUT""#).unwrap();
        assert_eq!(code, DiagnosticCode::Text("ETIMEDOUT".to_string()));
    }
}
