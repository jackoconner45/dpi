// JSON-RPC 2.0 envelopes, mirrored from `packages/mcp/src/protocol/jsonrpc.ts`.
//
// Field order is part of the wire format: the original builds each message as an object literal
// (`{ jsonrpc, id, method, params }`) and `JSON.stringify` writes the keys in that order. A server on
// the other end of a pipe sees those bytes, so the port serializes each envelope through
// [`Json`](crate::js_json::Json), whose object keeps declaration order. A `serde_json::Value` cannot:
// this workspace's `Map` is a `BTreeMap`, which would sort the keys.
//
// Parsing goes the other way and is order-insensitive, as JSON is: a message is read from any JSON
// text whose shape matches.

use serde_json::Value;

use crate::error::McpError;
use crate::js_json::Json;

/// A request or response id: a number or a string, as JSON-RPC allows.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum JsonRpcId {
    Number(Value),
    String(String),
}

impl JsonRpcId {
    /// The id as it is written: `1`, or `1` for a numeric string that is echoed back.
    pub fn display(&self) -> String {
        match self {
            Self::Number(number) => crate::js_json::stringify(number, None),
            Self::String(text) => text.clone(),
        }
    }

    /// The id as JSON.
    pub fn to_json(&self) -> Json {
        match self {
            Self::Number(number) => Json::from_value(number),
            Self::String(text) => Json::String(text.clone()),
        }
    }

    /// Whether the id is a number.
    pub fn is_number(&self) -> bool {
        matches!(self, Self::Number(_))
    }
}

impl From<i64> for JsonRpcId {
    fn from(value: i64) -> Self {
        Self::Number(Value::from(value))
    }
}

impl From<u64> for JsonRpcId {
    fn from(value: u64) -> Self {
        Self::Number(Value::from(value))
    }
}

impl From<String> for JsonRpcId {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<&str> for JsonRpcId {
    fn from(value: &str) -> Self {
        Self::String(value.to_string())
    }
}

/// The client's request ids and progress tokens are integers, but some servers echo them back as
/// strings (`"1"` for `1`). Mapping those to the integer is what makes the reply match, as in the
/// original's `normalizeOwnRequestId`.
pub fn normalize_own_request_id(id: &JsonRpcId) -> JsonRpcId {
    let JsonRpcId::String(text) = id else {
        return id.clone();
    };
    if !is_canonical_integer(text) {
        return id.clone();
    }
    // `Number(text)`: an integer that fits, else the nearest double, exactly as V8 converts.
    if let Ok(value) = text.parse::<i64>() {
        return JsonRpcId::Number(Value::from(value));
    }
    match text.parse::<f64>() {
        Ok(value) => match serde_json::Number::from_f64(value) {
            Some(number) => JsonRpcId::Number(Value::Number(number)),
            None => id.clone(),
        },
        Err(_) => id.clone(),
    }
}

/// `/^(0|[1-9]\d*)$/`: a decimal integer without sign, leading zero, or fraction.
fn is_canonical_integer(text: &str) -> bool {
    let bytes = text.as_bytes();
    match bytes.first() {
        None => false,
        Some(b'0') => bytes.len() == 1,
        Some(first) if first.is_ascii_digit() => bytes.iter().all(u8::is_ascii_digit),
        _ => false,
    }
}

/// A request from one peer to the other.
#[derive(Clone, Debug, PartialEq)]
pub struct JsonRpcRequest {
    pub id: JsonRpcId,
    pub method: String,
    /// The parameters, as ordered JSON: a request's own field order is what a server sees.
    pub params: Option<Json>,
}

/// A notification: a request without an id, which the peer does not answer.
#[derive(Clone, Debug, PartialEq)]
pub struct JsonRpcNotification {
    pub method: String,
    pub params: Option<Json>,
}

/// A JSON-RPC error object.
#[derive(Clone, Debug, PartialEq)]
pub struct JsonRpcErrorObject {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl JsonRpcErrorObject {
    /// The object as JSON, with `data` only when there is some.
    pub fn to_json(&self) -> Json {
        let mut fields = vec![
            ("code".to_string(), Json::Int(self.code)),
            ("message".to_string(), Json::String(self.message.clone())),
        ];
        if let Some(data) = &self.data {
            fields.push(("data".to_string(), Json::from_value(data)));
        }
        Json::Object(fields)
    }

    /// The object as a `serde_json` value, for callers that compare values rather than bytes.
    pub fn to_value(&self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("code".into(), Value::from(self.code));
        object.insert("message".into(), Value::String(self.message.clone()));
        if let Some(data) = &self.data {
            object.insert("data".into(), data.clone());
        }
        Value::Object(object)
    }
}

/// A successful response.
#[derive(Clone, Debug, PartialEq)]
pub struct JsonRpcSuccessResponse {
    pub id: JsonRpcId,
    /// The result, as ordered JSON: a response the client sends carries the handler's field order.
    pub result: Json,
}

impl JsonRpcSuccessResponse {
    /// The response as JSON: `jsonrpc`, `id`, then `result`.
    pub fn to_json(&self) -> Json {
        Json::Object(vec![
            ("jsonrpc".to_string(), Json::string("2.0")),
            ("id".to_string(), self.id.to_json()),
            ("result".to_string(), self.result.clone()),
        ])
    }
}

/// A failed response.
#[derive(Clone, Debug, PartialEq)]
pub struct JsonRpcErrorResponse {
    pub id: JsonRpcId,
    pub error: JsonRpcErrorObject,
}

impl JsonRpcErrorResponse {
    /// The response as JSON: `jsonrpc`, `id`, then `error`.
    pub fn to_json(&self) -> Json {
        Json::Object(vec![
            ("jsonrpc".to_string(), Json::string("2.0")),
            ("id".to_string(), self.id.to_json()),
            ("error".to_string(), self.error.to_json()),
        ])
    }
}

/// Either response shape.
#[derive(Clone, Debug, PartialEq)]
pub enum JsonRpcResponse {
    Success(JsonRpcSuccessResponse),
    Error(JsonRpcErrorResponse),
}

impl JsonRpcResponse {
    /// The id the response answers.
    pub fn id(&self) -> &JsonRpcId {
        match self {
            Self::Success(response) => &response.id,
            Self::Error(response) => &response.id,
        }
    }

    /// The response as JSON, with the fields in the original's order.
    pub fn to_json(&self) -> Json {
        match self {
            Self::Success(response) => response.to_json(),
            Self::Error(response) => response.to_json(),
        }
    }
}

/// A message as the client classifies it, in the order `McpClient.handleMessage` tries them:
/// response, then request, then notification.
#[derive(Clone, Debug, PartialEq)]
pub enum JsonRpcMessage {
    Request(JsonRpcRequest),
    Notification(JsonRpcNotification),
    Response(JsonRpcResponse),
}

impl JsonRpcMessage {
    /// The message as ordered JSON, exactly as the original's object literal writes it.
    pub fn to_json(&self) -> Json {
        match self {
            Self::Request(request) => {
                let mut fields = vec![
                    ("jsonrpc".to_string(), Json::string("2.0")),
                    ("id".to_string(), request.id.to_json()),
                    ("method".to_string(), Json::String(request.method.clone())),
                ];
                if let Some(params) = &request.params {
                    fields.push(("params".to_string(), params.clone()));
                }
                Json::Object(fields)
            }
            Self::Notification(notification) => {
                let mut fields = vec![
                    ("jsonrpc".to_string(), Json::string("2.0")),
                    (
                        "method".to_string(),
                        Json::String(notification.method.clone()),
                    ),
                ];
                if let Some(params) = &notification.params {
                    fields.push(("params".to_string(), params.clone()));
                }
                Json::Object(fields)
            }
            Self::Response(response) => response.to_json(),
        }
    }

    /// The message as one line of JSON without the newline, which is MCP's stdio framing.
    pub fn to_line(&self) -> String {
        self.to_json().to_string()
    }

    /// The message as a `serde_json` value, for callers that compare values rather than bytes.
    pub fn to_value(&self) -> Value {
        match self {
            Self::Request(request) => {
                let mut object = serde_json::Map::new();
                object.insert("jsonrpc".into(), Value::String("2.0".into()));
                object.insert("id".into(), id_value(&request.id));
                object.insert("method".into(), Value::String(request.method.clone()));
                if let Some(params) = &request.params {
                    object.insert("params".into(), params.to_value());
                }
                Value::Object(object)
            }
            Self::Notification(notification) => {
                let mut object = serde_json::Map::new();
                object.insert("jsonrpc".into(), Value::String("2.0".into()));
                object.insert("method".into(), Value::String(notification.method.clone()));
                if let Some(params) = &notification.params {
                    object.insert("params".into(), params.to_value());
                }
                Value::Object(object)
            }
            Self::Response(JsonRpcResponse::Success(response)) => {
                let mut object = serde_json::Map::new();
                object.insert("jsonrpc".into(), Value::String("2.0".into()));
                object.insert("id".into(), id_value(&response.id));
                object.insert("result".into(), response.result.to_value());
                Value::Object(object)
            }
            Self::Response(JsonRpcResponse::Error(response)) => {
                let mut object = serde_json::Map::new();
                object.insert("jsonrpc".into(), Value::String("2.0".into()));
                object.insert("id".into(), id_value(&response.id));
                object.insert("error".into(), response.error.to_value());
                Value::Object(object)
            }
        }
    }

    /// The method name, for requests and notifications.
    pub fn method(&self) -> Option<&str> {
        match self {
            Self::Request(request) => Some(&request.method),
            Self::Notification(notification) => Some(&notification.method),
            Self::Response(_) => None,
        }
    }
}

/// The JSON-RPC error codes the spec fixes, and the client reuses for validation failures.
pub mod codes {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
}

/// `isJsonRpcId`: a string or any finite number.
pub fn is_json_rpc_id(value: &Value) -> bool {
    match value {
        Value::String(_) => true,
        Value::Number(number) => number.as_f64().is_some_and(f64::is_finite),
        _ => false,
    }
}

/// An id as a `serde_json` value.
pub fn id_value(id: &JsonRpcId) -> Value {
    match id {
        JsonRpcId::Number(number) => number.clone(),
        JsonRpcId::String(text) => Value::String(text.clone()),
    }
}

fn id_of(value: &Value) -> Option<JsonRpcId> {
    match value {
        Value::String(text) => Some(JsonRpcId::String(text.clone())),
        Value::Number(number) => Some(JsonRpcId::Number(Value::Number(number.clone()))),
        _ => None,
    }
}

/// `isJsonRpcRequest`.
pub fn is_json_rpc_request(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    object.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
        && object.get("id").is_some_and(is_json_rpc_id)
        && object.get("method").is_some_and(Value::is_string)
}

/// `isJsonRpcNotification`: a method and no `id` key at all.
pub fn is_json_rpc_notification(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    object.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
        && !object.contains_key("id")
        && object.get("method").is_some_and(Value::is_string)
}

/// `isJsonRpcResponse`.
pub fn is_json_rpc_response(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return false;
    }
    if !object.get("id").is_some_and(is_json_rpc_id) {
        return false;
    }
    if object.contains_key("result") {
        return !object.contains_key("error");
    }
    match object.get("error") {
        Some(Value::Object(error)) => {
            error.get("code").is_some_and(Value::is_number)
                && error.get("message").is_some_and(Value::is_string)
        }
        _ => false,
    }
}

/// Split a response value into its two shapes, having already established which it is.
fn parse_response(object: &serde_json::Map<String, Value>) -> JsonRpcResponse {
    let id = object
        .get("id")
        .and_then(id_of)
        .expect("checked by is_json_rpc_response");
    if let Some(error) = object.get("error").and_then(Value::as_object) {
        let code = error
            .get("code")
            .and_then(Value::as_i64)
            .expect("checked by is_json_rpc_response");
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .expect("checked by is_json_rpc_response")
            .to_string();
        return JsonRpcResponse::Error(JsonRpcErrorResponse {
            id,
            error: JsonRpcErrorObject {
                code,
                message,
                data: error.get("data").cloned(),
            },
        });
    }
    JsonRpcResponse::Success(JsonRpcSuccessResponse {
        id,
        result: object
            .get("result")
            .map(Json::from_value)
            .unwrap_or(Json::Null),
    })
}

/// Classify a parsed JSON value as a JSON-RPC message, or fail with `invalidRequest`.
///
/// The order is `handleMessage`'s - response, request, notification - because a message carrying
/// both `result` and `method` is a response there, and classification must agree with dispatch.
pub fn parse_json_rpc_message(value: Value) -> Result<JsonRpcMessage, McpError> {
    if is_json_rpc_response(&value) {
        let object = value.as_object().expect("checked");
        return Ok(JsonRpcMessage::Response(parse_response(object)));
    }
    if is_json_rpc_request(&value) {
        let object = value.as_object().expect("checked");
        return Ok(JsonRpcMessage::Request(JsonRpcRequest {
            id: id_of(&object["id"]).expect("checked"),
            method: object["method"].as_str().expect("checked").to_string(),
            params: object.get("params").map(Json::from_value),
        }));
    }
    if is_json_rpc_notification(&value) {
        let object = value.as_object().expect("checked");
        return Ok(JsonRpcMessage::Notification(JsonRpcNotification {
            method: object["method"].as_str().expect("checked").to_string(),
            params: object.get("params").map(Json::from_value),
        }));
    }
    Err(McpError::protocol(
        codes::INVALID_REQUEST,
        "Invalid JSON-RPC message",
    ))
}

/// Parse one JSON text as a JSON-RPC message. A parse failure is reported as a transport error, as
/// the original's `JSON.parse` throwing out of the reader's `onError` path is.
pub fn parse_json_rpc_text(text: &str) -> Result<JsonRpcMessage, McpError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| McpError::Transport(format!("Invalid JSON in MCP message: {error}")))?;
    parse_json_rpc_message(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_line_puts_params_after_method() {
        let message = JsonRpcMessage::Request(JsonRpcRequest {
            id: 1i64.into(),
            method: "initialize".into(),
            params: Some(Json::from_value(
                &serde_json::json!({ "protocolVersion": "2025-11-25" }),
            )),
        });
        assert_eq!(
            message.to_line(),
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#
        );
    }

    #[test]
    fn notification_omits_params_when_absent() {
        let message = JsonRpcMessage::Notification(JsonRpcNotification {
            method: "notifications/initialized".into(),
            params: None,
        });
        assert_eq!(
            message.to_line(),
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#
        );
    }

    #[test]
    fn self_echoed_string_ids_normalize_to_numbers() {
        assert_eq!(
            normalize_own_request_id(&JsonRpcId::from("12")),
            JsonRpcId::from(12i64)
        );
        assert_eq!(
            normalize_own_request_id(&JsonRpcId::from("012")),
            JsonRpcId::from("012")
        );
        assert_eq!(
            normalize_own_request_id(&JsonRpcId::from("a")),
            JsonRpcId::from("a")
        );
    }

    #[test]
    fn a_reply_with_result_and_error_is_not_a_response() {
        let value = serde_json::json!({"jsonrpc":"2.0","id":1,"result":{},"error":{"code":1,"message":"x"}});
        assert!(!is_json_rpc_response(&value));
    }

    #[test]
    fn error_results_keep_data_and_write_their_fields_in_order() {
        let value = serde_json::json!({"id":1,"jsonrpc":"2.0","error":{"message":"tool failed","code":1234,"data":{"retryable":false}}});
        let message = parse_json_rpc_message(value).expect("valid");
        assert_eq!(
            message.to_line(),
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":1234,"message":"tool failed","data":{"retryable":false}}}"#
        );
    }

    #[test]
    fn a_response_writes_jsonrpc_id_then_result() {
        let message = parse_json_rpc_message(serde_json::json!({
            "result": {"ok": true}, "id": 7, "jsonrpc": "2.0",
        }))
        .expect("valid");
        assert_eq!(
            message.to_line(),
            r#"{"jsonrpc":"2.0","id":7,"result":{"ok":true}}"#
        );
    }
}
