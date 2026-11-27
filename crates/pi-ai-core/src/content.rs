// The content blocks an assistant message or a tool result is made of.
//
// `types.ts` declares four block shapes (`TextContent`, `ThinkingContent`, `ImageContent`,
// `ToolCall`) and every message picks a subset:
//
//   * `AssistantMessage.content`: text | thinking | toolCall
//   * `UserMessage.content` blocks:  text | image
//   * `ToolResultMessage.content`:   text | image
//
// Those subsets are separate types here (`AssistantContent`, `UserContentBlock`, and the tool
// result reusing `UserContentBlock`) because the original enforces them in the type system and a
// provider adapter receiving an image in an assistant message would be a wire bug. The blocks
// themselves are single structs, as in the original: `textSignature`, `thinkingSignature`,
// `redacted`, `thoughtSignature`, `namespace` and `argumentsError` are optional members of their
// block rather than separate variants.

use serde::{Deserialize, Serialize};

use crate::extra::Extra;
use crate::js_number::JsNumber;
use crate::json::JsonObject;

/// `TextSignatureV1`: the replay metadata some providers put in `textSignature`.
///
/// The original stores it as *text* (a JSON string inside `TextContent.textSignature`), because the
/// field also carries legacy plain ids. This struct is the parsed form, for callers that need to
/// read it, and it is not part of any wire format of its own: `v` is a number because
/// `TextSignatureV1.v` is the literal `1`, and a caller that parses a different version gets the
/// number rather than a failure, which is what a JSON reader would see.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextSignature {
    /// Schema version. Only `1` is defined.
    pub v: JsNumber,
    /// Provider message id.
    pub id: String,
    /// The phase of a streamed reply, for providers that mark one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<TextSignaturePhase>,
}

/// `phase` of a [`TextSignature`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextSignaturePhase {
    /// The model is narrating its work.
    Commentary,
    /// The model's answer.
    FinalAnswer,
}

/// A text block.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextContent {
    /// Always `"text"`.
    #[serde(rename = "type")]
    pub kind: TextKind,
    /// The text.
    pub text: String,
    /// Provider replay metadata: a legacy id string, or a serialised [`TextSignature`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_signature: Option<String>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// The literal `"text"` tag of [`TextContent`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TextKind {
    /// `"text"`.
    #[serde(rename = "text")]
    Text,
}

impl TextContent {
    /// A block with no signature.
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            kind: TextKind::Text,
            text: text.into(),
            text_signature: None,
            extra: Extra::new(),
        }
    }
}

/// A reasoning block.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingContent {
    /// Always `"thinking"`.
    #[serde(rename = "type")]
    pub kind: ThinkingKind,
    /// The reasoning text, empty for a redacted block.
    pub thinking: String,
    /// Opaque provider replay data: Anthropic's signature, or the encrypted redacted payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_signature: Option<String>,
    /// Set when a safety filter redacted the text; the payload is in `thinking_signature`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redacted: Option<bool>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// The literal `"thinking"` tag of [`ThinkingContent`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThinkingKind {
    /// `"thinking"`.
    #[serde(rename = "thinking")]
    Thinking,
}

impl ThinkingContent {
    /// A block with no signature and no redaction flag.
    #[must_use]
    pub fn new(thinking: impl Into<String>) -> Self {
        Self {
            kind: ThinkingKind::Thinking,
            thinking: thinking.into(),
            thinking_signature: None,
            redacted: None,
            extra: Extra::new(),
        }
    }
}

/// An image block.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageContent {
    /// Always `"image"`.
    #[serde(rename = "type")]
    pub kind: ImageKind,
    /// Base64-encoded bytes. Kept as text, not decoded: the wire form is the base64 text, and
    /// decoding it here would only have to re-encode it identically later.
    pub data: String,
    /// The media type, e.g. `"image/jpeg"`.
    pub mime_type: String,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// The literal `"image"` tag of [`ImageContent`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImageKind {
    /// `"image"`.
    #[serde(rename = "image")]
    Image,
}

impl ImageContent {
    /// A block for base64 payload `data` of type `mime_type`.
    #[must_use]
    pub fn new(data: impl Into<String>, mime_type: impl Into<String>) -> Self {
        Self {
            kind: ImageKind::Image,
            data: data.into(),
            mime_type: mime_type.into(),
            extra: Extra::new(),
        }
    }
}

/// A tool call the model asked for.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCall {
    /// Always `"toolCall"`.
    #[serde(rename = "type")]
    pub kind: ToolCallKind,
    /// Provider-assigned call id, echoed back on the tool result.
    pub id: String,
    /// The tool's name.
    pub name: String,
    /// The arguments, parsed. `{}` when `arguments_error` is set.
    pub arguments: JsonObject,
    /// Google's opaque replay signature for reusing thought context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
    /// OpenAI Responses namespace for a dynamically loaded or namespaced tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    /// Set when the model's complete argument text was not a JSON object. `arguments` is then `{}`
    /// and tool argument validation fails with this description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments_error: Option<String>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// The literal `"toolCall"` tag of [`ToolCall`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolCallKind {
    /// `"toolCall"`.
    #[serde(rename = "toolCall")]
    ToolCall,
}

impl ToolCall {
    /// A call with parsed arguments and no provider metadata.
    #[must_use]
    pub fn new(id: impl Into<String>, name: impl Into<String>, arguments: JsonObject) -> Self {
        Self {
            kind: ToolCallKind::ToolCall,
            id: id.into(),
            name: name.into(),
            arguments,
            thought_signature: None,
            namespace: None,
            arguments_error: None,
            extra: Extra::new(),
        }
    }
}

/// The blocks an `AssistantMessage` may hold, in any mix.
///
/// Untagged rather than internally tagged: each block already carries its own single-variant `type`
/// field, which is what discriminates the arms, and `serde`'s internal tagging cannot wrap a newtype
/// variant whose inner struct declares the tag itself. Exactly one arm can match, because a
/// `TextContent` requires `type: "text"` and no other arm accepts that value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AssistantContent {
    /// A text block.
    Text(TextContent),
    /// A reasoning block.
    Thinking(ThinkingContent),
    /// A tool call.
    ToolCall(ToolCall),
}

impl From<TextContent> for AssistantContent {
    fn from(value: TextContent) -> Self {
        Self::Text(value)
    }
}

impl From<ThinkingContent> for AssistantContent {
    fn from(value: ThinkingContent) -> Self {
        Self::Thinking(value)
    }
}

impl From<ToolCall> for AssistantContent {
    fn from(value: ToolCall) -> Self {
        Self::ToolCall(value)
    }
}

/// The blocks a user message or a tool result may hold: `TextContent | ImageContent`.
///
/// Untagged for the reason given on [`AssistantContent`]: the block's own `type` field is the
/// discriminant.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UserContentBlock {
    /// A text block.
    #[serde(rename = "text")]
    Text(TextContent),
    /// An image block.
    #[serde(rename = "image")]
    Image(ImageContent),
}

impl From<TextContent> for UserContentBlock {
    fn from(value: TextContent) -> Self {
        Self::Text(value)
    }
}

impl From<ImageContent> for UserContentBlock {
    fn from(value: ImageContent) -> Self {
        Self::Image(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_block_writes_the_literal_tag_and_omits_absent_optional_fields() {
        let block = TextContent::new("hi");
        assert_eq!(
            serde_json::to_string(&block).unwrap(),
            r#"{"type":"text","text":"hi"}"#
        );
    }

    #[test]
    fn image_block_uses_camel_case_mime_type() {
        let block = ImageContent::new("QUJD", "image/png");
        assert_eq!(
            serde_json::to_string(&block).unwrap(),
            r#"{"type":"image","data":"QUJD","mimeType":"image/png"}"#
        );
    }

    #[test]
    fn tool_call_round_trips_nested_arguments() {
        let mut arguments = JsonObject::new();
        arguments.insert("path", "/tmp/x");
        arguments.insert("nested", serde_json::json!({"deep": [1, 2.5, null]}));
        let call = ToolCall::new("call_1", "read", arguments);
        let text = serde_json::to_string(&call).unwrap();
        assert_eq!(
            text,
            r#"{"type":"toolCall","id":"call_1","name":"read","arguments":{"path":"/tmp/x","nested":{"deep":[1,2.5,null]}}}"#
        );
        let parsed: ToolCall = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed, call);
    }

    #[test]
    fn redacted_thinking_keeps_its_flag() {
        let block = ThinkingContent {
            redacted: Some(true),
            thinking_signature: Some("opaque".to_string()),
            ..ThinkingContent::new("")
        };
        assert_eq!(
            serde_json::to_string(&block).unwrap(),
            r#"{"type":"thinking","thinking":"","thinkingSignature":"opaque","redacted":true}"#
        );
    }

    #[test]
    fn content_unions_dispatch_on_the_type_tag() {
        let text: AssistantContent = serde_json::from_str(r#"{"type":"text","text":"a"}"#).unwrap();
        assert!(matches!(text, AssistantContent::Text(_)));
        let call: AssistantContent =
            serde_json::from_str(r#"{"type":"toolCall","id":"i","name":"n","arguments":{}}"#)
                .unwrap();
        assert!(matches!(call, AssistantContent::ToolCall(_)));
        // A thinking block is not valid assistant content.
        assert!(
            serde_json::from_str::<AssistantContent>(
                r#"{"type":"image","data":"a","mimeType":"b"}"#
            )
            .is_err()
        );
        let user: UserContentBlock =
            serde_json::from_str(r#"{"type":"image","data":"a","mimeType":"b"}"#).unwrap();
        assert!(matches!(user, UserContentBlock::Image(_)));
    }
}
