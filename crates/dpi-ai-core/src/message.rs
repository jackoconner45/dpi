// The four message kinds and the transcript's message union.
//
// `Message = SystemMessage | UserMessage | AssistantMessage | ToolResultMessage`, discriminated by
// `role`. Each struct keeps its `role` as a literal-typed field rather than relying on an enum-level
// tag, because the original's objects carry `role` as data (session files contain it, and
// `utils/transcript.ts` reads `message.role` off arbitrary values), and because a flattened
// untagged union would lose unknown members at the wrong level.
//
// `Message` is therefore an untagged union over the four structs in the original's order. Because
// each struct's `role` is a distinct single-variant enum, exactly one arm can match, so the union is
// not ambiguous.

use serde::{Deserialize, Serialize};

use crate::content::{AssistantContent, TextContent, UserContentBlock};
use crate::diagnostics::AssistantMessageDiagnostic;
use crate::extra::Extra;
use crate::ids::{Api, ProviderId};
use crate::js_number::JsNumber;
use crate::json::{JsonObject, JsonValue, OrderedMap};
use crate::model::ModelThinkingLevel;
use crate::tool::{Tool, ToolReference};
use crate::usage::Usage;

/// A system message: instructions and tool declarations at one point in the transcript.
///
/// The leading system message is the system prompt. Later ones add `content`, replace or remove
/// named `sections`, and change the tool set with `tools_added`/`tools_removed`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemMessage {
    /// Always `"system"`.
    pub role: SystemRole,
    /// Instruction text. On the leading message this is the base prompt; later, additions.
    ///
    /// `string | TextContent[]` in the original, so it is [`SystemContent`].
    pub content: SystemContent,
    /// Named, ordered prompt sections, rendered after `content`. Later messages replace a section
    /// by name and `null` removes it.
    ///
    /// `Record<string, string | null>`; [`OrderedMap`](crate::json::OrderedMap) keeps insertion
    /// order and the outer `Option` is only the null case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sections: Option<OrderedMap<Option<String>>>,
    /// Complete definitions of tools that become available at this point.
    ///
    /// Declared before `timestamp` because `serde` serialises in declaration order and the recorded
    /// oracle (`tests/ai_types_oracle.rs`) fixes that order for the type: `toolsAdded` then
    /// `timestamp`. A system message replayed on the RPC wire carries the two the other way round,
    /// which comes from the event path's own object, not from this type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_added: Option<Vec<Tool>>,
    /// Tools that stop being available at this point.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_removed: Option<Vec<ToolReference>>,
    /// Unix timestamp in milliseconds.
    pub timestamp: JsNumber,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// The literal `"system"` role of [`SystemMessage`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SystemRole {
    /// `"system"`.
    #[serde(rename = "system")]
    System,
}

/// `SystemMessage.content`: `string | TextContent[]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SystemContent {
    /// Plain prompt text.
    Text(String),
    /// Structured text blocks.
    Blocks(Vec<TextContent>),
}

impl Default for SystemContent {
    fn default() -> Self {
        Self::Text(String::new())
    }
}

impl From<&str> for SystemContent {
    fn from(value: &str) -> Self {
        Self::Text(value.to_string())
    }
}

impl From<String> for SystemContent {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

/// A user message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserMessage {
    /// Always `"user"`.
    pub role: UserRole,
    /// `string | (TextContent | ImageContent)[]`.
    pub content: UserContent,
    /// Unix timestamp in milliseconds.
    pub timestamp: JsNumber,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// The literal `"user"` role of [`UserMessage`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UserRole {
    /// `"user"`.
    #[serde(rename = "user")]
    User,
}

/// `UserMessage.content`: a plain string, or text and image blocks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UserContent {
    /// Plain text.
    Text(String),
    /// Text and images.
    Blocks(Vec<UserContentBlock>),
}

impl Default for UserContent {
    fn default() -> Self {
        Self::Text(String::new())
    }
}

impl From<&str> for UserContent {
    fn from(value: &str) -> Self {
        Self::Text(value.to_string())
    }
}

impl From<String> for UserContent {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

/// One assistant response.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantMessage {
    /// Always `"assistant"`.
    pub role: AssistantRole,
    /// Text, reasoning and tool-call blocks in emission order.
    pub content: Vec<AssistantContent>,
    /// The transport that produced this response.
    pub api: Api,
    /// The provider asked.
    pub provider: ProviderId,
    /// The model id asked for.
    pub model: String,
    /// The concrete model the provider reported, when it did. May equal `model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_model: Option<String>,
    /// A provider response/message identifier, when the API exposes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    /// The exact provider-native effort level used. Absent for legacy or unmanaged responses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_thinking_level: Option<String>,
    /// The dpi thinking level the agent loop requested. Absent outside the agent loop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<ModelThinkingLevel>,
    /// Redacted provider/runtime diagnostics for failures and recoveries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Vec<AssistantMessageDiagnostic>>,
    /// Token usage and cost.
    pub usage: Usage,
    /// How the response ended.
    pub stop_reason: StopReason,
    /// The handle of a deferred response that has not been fetched yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred: Option<DeferredHandle>,
    /// What went wrong, for `error` and `aborted` stops.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// The provider's own stop-reason text, kept for debugging.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_stop_reason: Option<String>,
    /// Whether the model explicitly ended its turn. Does not affect agent control flow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_turn: Option<bool>,
    /// Unix timestamp in milliseconds when the request started.
    pub timestamp: JsNumber,
    /// Milliseconds from `timestamp` until the response ended, on a monotonic clock.
    ///
    /// Set by [`AssistantMessageEventStream`](crate::stream::AssistantMessageEventStream) on the
    /// final message of a response it saw start; absent for legacy messages and deferred results
    /// fetched later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<JsNumber>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

impl AssistantMessage {
    /// A pending response with no content, the state every adapter starts a stream from.
    #[must_use]
    pub fn pending(
        api: Api,
        provider: ProviderId,
        model: impl Into<String>,
        timestamp: JsNumber,
    ) -> Self {
        Self {
            role: AssistantRole::Assistant,
            content: Vec::new(),
            api,
            provider,
            model: model.into(),
            response_model: None,
            response_id: None,
            provider_thinking_level: None,
            thinking_level: None,
            diagnostics: None,
            usage: Usage::zero(),
            stop_reason: StopReason::Pending,
            deferred: None,
            error_message: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp,
            duration_ms: None,
            extra: Extra::new(),
        }
    }

    /// The concatenated text blocks, as a consumer renders them.
    #[must_use]
    pub fn text(&self) -> String {
        let mut text = String::new();
        for block in &self.content {
            if let AssistantContent::Text(content) = block {
                text.push_str(&content.text);
            }
        }
        text
    }
}

/// The literal `"assistant"` role of [`AssistantMessage`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AssistantRole {
    /// `"assistant"`.
    #[serde(rename = "assistant")]
    Assistant,
}

/// `StopReason`: how a response ended.
///
/// `"pending"` is the in-flight state; a terminal message is never pending.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StopReason {
    /// Still streaming.
    Pending,
    /// The model finished its turn.
    Stop,
    /// The output token cap was reached.
    Length,
    /// The model asked for a tool call.
    ToolUse,
    /// The request failed.
    Error,
    /// The caller cancelled the request.
    Aborted,
    /// The provider returned a durable handle for a later fetch.
    Deferred,
}

/// A provider token for a response that is being produced asynchronously.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeferredHandle {
    /// The provider that accepted the request.
    pub provider: String,
    /// The model id asked for.
    pub model_id: String,
    /// The API that accepted the request.
    pub api: String,
    /// The provider token: a response id, or a batch id plus row id.
    pub id: String,
    /// Unix timestamp in milliseconds after which the handle is not usable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<JsNumber>,
    /// How long to wait before the next status check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_after_ms: Option<JsNumber>,
    /// Provider conversion data needed to rebuild the final assistant message.
    ///
    /// `JsonValue`, so `null` is a value; see [`ToolResultMessage::details`].
    #[serde(
        default,
        with = "crate::json::optional_json_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub data: Option<JsonValue>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// A tool's result, appended to the transcript after the tool ran.
///
/// The original's `ToolResultMessage<TDetails>` maps `details` through `JsonRepresentation<TDetails>`.
/// That mapping is a type-level transformation: at runtime `details` is whatever the tool returned,
/// so it is a [`JsonValue`](crate::json::JsonValue) here and no fidelity is lost.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResultMessage {
    /// Always `"toolResult"`.
    pub role: ToolResultRole,
    /// The `id` of the [`ToolCall`](crate::content::ToolCall) this answers.
    pub tool_call_id: String,
    /// The tool's name.
    pub tool_name: String,
    /// Text and images the model sees.
    pub content: Vec<UserContentBlock>,
    /// Arbitrary structured details for logs or UI rendering. Not sent to the model.
    ///
    /// Three states, not two: absent, `null`, and a value. `optional_json_value` keeps a present
    /// `null` distinct from an absent member, because a tool that returns `null` details wrote a
    /// value and a replay must keep it.
    #[serde(
        default,
        with = "crate::json::optional_json_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub details: Option<JsonValue>,
    /// Usage from the tool execution itself. Not part of LLM context accounting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Calls this tool made to other tools. Kept for the session record, not sent to the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nested_calls: Option<NestedToolCalls>,
    /// Whether the tool failed.
    pub is_error: bool,
    /// Unix timestamp in milliseconds when the result was created.
    pub timestamp: JsNumber,
    /// Milliseconds the tool took, on a monotonic clock. Absent for legacy results.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<JsNumber>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// The literal `"toolResult"` role of [`ToolResultMessage`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolResultRole {
    /// `"toolResult"`.
    #[serde(rename = "toolResult")]
    ToolResult,
}

/// A tool call another tool made while it ran, e.g. from a codemode script.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NestedToolCallRecord {
    /// The nested call's id.
    pub id: String,
    /// The nested tool's name.
    pub name: String,
    /// The arguments. Omitted when over the size limit; `arguments_bytes` then gives their size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<JsonObject>,
    /// UTF-8 size of the arguments as JSON, set when `arguments` is omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments_bytes: Option<JsNumber>,
    /// Whether the call finished, failed, or was still running.
    pub status: NestedToolCallStatus,
    /// How long the nested call took.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<JsNumber>,
    /// Error text, truncated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `NestedToolCallRecord.status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NestedToolCallStatus {
    /// The call finished successfully.
    Ok,
    /// The call failed.
    Error,
    /// The call was still running when the calling tool finished.
    Unfinished,
}

/// Bounded record of the nested calls a tool made. Results are not recorded.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NestedToolCalls {
    /// The calls, in order.
    pub calls: Vec<NestedToolCallRecord>,
    /// False when calls were dropped, arguments omitted, or calls had not finished.
    pub complete: bool,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `Message`: any transcript entry the model may see.
///
/// The variants differ in size - an assistant message carries usage, diagnostics and a content
/// vector - and clippy suggests boxing the large one. It is not boxed: the union mirrors the wire
/// type, a transcript is a `Vec<Message>` that is built and walked far more often than it is moved
/// between variants, and a `Box` would put an allocation behind every field access for no gain in a
/// value that is never swapped in place.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Message {
    /// A system message.
    System(SystemMessage),
    /// A user message.
    User(UserMessage),
    /// An assistant response.
    Assistant(AssistantMessage),
    /// A tool result.
    ToolResult(ToolResultMessage),
}

impl Message {
    /// This message's timestamp, in milliseconds.
    ///
    /// Every variant carries one, so a caller that only needs ordering (`estimateContextTokens`'
    /// "was a newer prefix message inserted after this response?") does not have to match on the
    /// variant to reach it.
    #[must_use]
    pub fn timestamp(&self) -> &JsNumber {
        match self {
            Self::System(message) => &message.timestamp,
            Self::User(message) => &message.timestamp,
            Self::Assistant(message) => &message.timestamp,
            Self::ToolResult(message) => &message.timestamp,
        }
    }

    /// The `role` string the original reads off arbitrary transcript entries.
    #[must_use]
    pub fn role(&self) -> &'static str {
        match self {
            Self::System(_) => "system",
            Self::User(_) => "user",
            Self::Assistant(_) => "assistant",
            Self::ToolResult(_) => "toolResult",
        }
    }
}

impl From<SystemMessage> for Message {
    fn from(value: SystemMessage) -> Self {
        Self::System(value)
    }
}

impl From<UserMessage> for Message {
    fn from(value: UserMessage) -> Self {
        Self::User(value)
    }
}

impl From<AssistantMessage> for Message {
    fn from(value: AssistantMessage) -> Self {
        Self::Assistant(value)
    }
}

impl From<ToolResultMessage> for Message {
    fn from(value: ToolResultMessage) -> Self {
        Self::ToolResult(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_user_message_with_plain_text_writes_a_bare_string_content() {
        let message = Message::User(UserMessage {
            role: UserRole::User,
            content: UserContent::Text("hello".to_string()),
            timestamp: JsNumber::new(1700000000000.0),
            extra: Extra::new(),
        });
        assert_eq!(
            serde_json::to_string(&message).unwrap(),
            r#"{"role":"user","content":"hello","timestamp":1700000000000}"#
        );
    }

    #[test]
    fn the_message_union_dispatches_on_role() {
        let cases = [
            r#"{"role":"system","content":"p","timestamp":0}"#,
            r#"{"role":"user","content":"u","timestamp":1}"#,
            r#"{"role":"assistant","content":[],"api":"a","provider":"p","model":"m","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},"stopReason":"pending","timestamp":2}"#,
            r#"{"role":"toolResult","toolCallId":"c","toolName":"t","content":[],"isError":false,"timestamp":3}"#,
        ];
        let expected = ["system", "user", "assistant", "toolResult"];
        for (text, role) in cases.iter().zip(expected) {
            let message: Message = serde_json::from_str(text).unwrap();
            assert_eq!(message.role(), role);
            assert_eq!(serde_json::to_string(&message).unwrap(), *text);
        }
    }

    #[test]
    fn a_pending_assistant_message_writes_every_required_member() {
        let message = AssistantMessage::pending(
            Api::from("anthropic-messages"),
            ProviderId::from("anthropic"),
            "claude-x",
            JsNumber::new(7.0),
        );
        assert_eq!(
            serde_json::to_string(&message).unwrap(),
            r#"{"role":"assistant","content":[],"api":"anthropic-messages","provider":"anthropic","model":"claude-x","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},"stopReason":"pending","timestamp":7}"#
        );
    }

    #[test]
    fn a_deeply_nested_tool_result_round_trips() {
        let text = r#"{"role":"toolResult","toolCallId":"call_9","toolName":"search","content":[{"type":"text","text":"found"},{"type":"image","data":"iVBORw0KGgo=","mimeType":"image/png"}],"details":{"hits":[{"score":0.5,"doc":{"id":1,"tags":["a","b"],"meta":{"nested":{"deep":null}}}}],"count":1},"isError":false,"timestamp":9}"#;
        let message: Message = serde_json::from_str(text).unwrap();
        assert_eq!(serde_json::to_string(&message).unwrap(), text);
        let Message::ToolResult(result) = &message else {
            panic!("expected a tool result");
        };
        assert_eq!(result.content.len(), 2);
    }

    #[test]
    fn absent_and_null_optional_members_are_distinguished() {
        let absent = r#"{"role":"toolResult","toolCallId":"c","toolName":"t","content":[],"isError":true,"timestamp":1}"#;
        let message: Message = serde_json::from_str(absent).unwrap();
        assert_eq!(serde_json::to_string(&message).unwrap(), absent);

        // `details: null` is a value, not an absence: `details` is typed `JsonValue`, so `null` is
        // the `null` variant and has to survive the round trip.
        let nulled = r#"{"role":"toolResult","toolCallId":"c","toolName":"t","content":[],"details":null,"isError":true,"timestamp":1}"#;
        let message: Message = serde_json::from_str(nulled).unwrap();
        assert_eq!(serde_json::to_string(&message).unwrap(), nulled);
        let Message::ToolResult(result) = &message else {
            panic!("expected a tool result");
        };
        assert_eq!(result.details, Some(JsonValue::Null));
    }
}
