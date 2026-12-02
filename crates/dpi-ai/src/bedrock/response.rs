// The ConverseStream reply, as the adapter sees it: the event items the SDK decodes out of the
// event-stream frames, and the assistant message they assemble.
//
// Two layers, and the port keeps them apart because the original does:
//
//   * [`StreamItem`] is one decoded union member (`messageStart`, `contentBlockDelta`, …), which is
//     also what `onProviderStreamEvent` is handed. Its JSON form is the SDK's decoded item, member
//     order included, because a caller that records that hook records exactly this.
//   * [`StreamState`] is the adapter's own state machine: it appends to one `AssistantMessage`, keeps
//     the open blocks off the message, and pushes the protocol's events.
//
// Three details of that state machine are the ones a re-implementation gets wrong:
//
//   * **Text and reasoning blocks have no start event.** `handleContentBlockStart` is only sent for a
//     tool use, so a text or reasoning block is created by its first delta, and the block's index on
//     the message is not the wire's `contentBlockIndex`. The map between them is the whole reason the
//     state exists.
//   * **A tool call's arguments are streamed.** They are reassembled by
//     [`dpi_ai_core::streaming_json`]'s per-call parser, and the partial object is the block's
//     `arguments` as the answer arrives.
//   * **Encrypted reasoning is joined, not accumulated on the block.** The chunks stay in the state
//     and become `thinkingSignature` when the block ends, or when the stream settles without stopping
//     it, because a `Uint8Array` on a block would be persisted as a JSON object ten times its size.
//
// An exception frame is not an item: the SDK throws it from inside the iterator, so it never reaches
// `onProviderStreamEvent` and never becomes a partial update. [`decode_frame`] reports it separately
// for that reason.
//
// A frame body is wire input, so a member this decoder cannot use is an error rather than a panic or a
// silent default: an unknown `:event-type`, a missing `contentBlockIndex`, a body that is not JSON.
// The SDK's own deserialiser fails inside its schema reader with a different message; the turn ends
// the same way.

use dpi_ai_core::content::{AssistantContent, ThinkingContent, ToolCall};
use dpi_ai_core::json::{JsonObject, JsonValue};
use dpi_ai_core::model::Model;
use dpi_ai_core::stream::{AssistantMessageEvent, StreamSender};
use dpi_ai_core::{AssistantMessage, JsNumber, TextContent};

use crate::bedrock::base64;
use crate::bedrock::eventstream::Frame;
use crate::bedrock_capabilities;
use crate::models::calculate_cost;

/// `REDACTED_THINKING_PLACEHOLDER`: the text a redacted reasoning block shows, matching Anthropic's.
pub const REDACTED_THINKING_PLACEHOLDER: &str = "[Reasoning redacted]";

/// The modeled exceptions a ConverseStream frame can carry, with the name the SDK gives them.
///
/// The wire's `:exception-type` is the union member (`throttlingException`); the SDK's deserialiser
/// answers with the modeled exception, whose `name` is capitalised. Both matter: the name is what the
/// error prefix is looked up by, and the diagnostic's `errorCode` is taken from it.
const MODELED_EXCEPTIONS: &[(&str, &str)] = &[
    ("internalServerException", "InternalServerException"),
    ("modelStreamErrorException", "ModelStreamErrorException"),
    ("validationException", "ValidationException"),
    ("throttlingException", "ThrottlingException"),
    ("serviceUnavailableException", "ServiceUnavailableException"),
];

/// One token-usage detail: a cache tier's input tokens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheDetail {
    /// `"1h"`, `"5m"`, or whatever the provider reports.
    pub ttl: Option<String>,
    /// The input tokens written with that tier.
    pub input_tokens: Option<i64>,
}

/// `TokenUsage`: the metadata event's usage.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TokenUsage {
    /// Prompt tokens.
    pub input_tokens: Option<i64>,
    /// Completion tokens.
    pub output_tokens: Option<i64>,
    /// The provider's total.
    pub total_tokens: Option<i64>,
    /// Prompt tokens served from cache.
    pub cache_read_input_tokens: Option<i64>,
    /// Prompt tokens written to cache.
    pub cache_write_input_tokens: Option<i64>,
    /// The per-tier cache write split, when the provider reports one.
    pub cache_details: Option<Vec<CacheDetail>>,
}

/// The `toolUse` member a block-start event can carry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolUseStart {
    /// The provider's call id.
    pub tool_use_id: Option<String>,
    /// The tool's name.
    pub name: Option<String>,
}

/// `ContentBlockStart.start`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContentBlockStart {
    /// The tool use, when this block is one.
    pub tool_use: Option<ToolUseStart>,
}

/// `ContentBlockDelta.delta`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContentBlockDelta {
    /// Text for a text block.
    pub text: Option<String>,
    /// More of a tool call's argument JSON.
    pub tool_use_input: Option<String>,
    /// A reasoning delta: readable text, a signature, an opaque payload, or a mix.
    pub reasoning: Option<ReasoningDelta>,
}

/// One reasoning delta's members.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReasoningDelta {
    /// Readable reasoning text.
    pub text: Option<String>,
    /// The Anthropic signature, which arrives after the text.
    pub signature: Option<String>,
    /// The encrypted payload, which is opaque and replayed verbatim.
    pub redacted_content: Option<Vec<u8>>,
}

/// One decoded union member of `ConverseStreamOutput`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamItem {
    /// `messageStart`.
    MessageStart {
        /// Always `"assistant"`; anything else fails the turn.
        role: String,
    },
    /// `contentBlockStart`.
    ContentBlockStart {
        /// The block's start data, which is empty for every block type but a tool use.
        start: Option<ContentBlockStart>,
        /// The wire index of the block.
        content_block_index: i64,
    },
    /// `contentBlockDelta`.
    ContentBlockDelta {
        /// What arrived.
        delta: Option<ContentBlockDelta>,
        /// The wire index of the block.
        content_block_index: i64,
    },
    /// `contentBlockStop`.
    ContentBlockStop {
        /// The wire index of the block.
        content_block_index: i64,
    },
    /// `messageStop`.
    MessageStop {
        /// The provider's stop reason.
        stop_reason: Option<String>,
    },
    /// `metadata`: usage and metrics.
    Metadata {
        /// Token usage, when the event carries it.
        usage: Option<TokenUsage>,
    },
}

impl StreamItem {
    /// The SDK's decoded item, as JSON: the union member's name and its members in schema order.
    ///
    /// This is what `onProviderStreamEvent` observes, so its shape is a contract: a tool use's start
    /// is `{"contentBlockStart":{"start":{"toolUse":{…}},"contentBlockIndex":0}}`, and an encrypted
    /// payload is the base64 the wire carried.
    #[must_use]
    pub fn to_json(&self) -> JsonObject {
        let mut object = JsonObject::new();
        match self {
            Self::MessageStart { role } => {
                object.insert(
                    "messageStart",
                    object_of([("role", JsonValue::from(role.clone()))]),
                );
            }
            Self::ContentBlockStart {
                start,
                content_block_index,
            } => {
                let mut members = JsonObject::new();
                if let Some(start) = start {
                    if let Some(tool_use) = &start.tool_use {
                        let mut inner = JsonObject::new();
                        if let Some(id) = &tool_use.tool_use_id {
                            inner.insert("toolUseId", JsonValue::from(id.clone()));
                        }
                        if let Some(name) = &tool_use.name {
                            inner.insert("name", JsonValue::from(name.clone()));
                        }
                        members.insert("start", object_of([("toolUse", JsonValue::Object(inner))]));
                    }
                }
                members.insert("contentBlockIndex", JsonValue::from(*content_block_index));
                object.insert("contentBlockStart", JsonValue::Object(members));
            }
            Self::ContentBlockDelta {
                delta,
                content_block_index,
            } => {
                let mut members = JsonObject::new();
                if let Some(delta) = delta {
                    members.insert("delta", delta.to_json());
                }
                members.insert("contentBlockIndex", JsonValue::from(*content_block_index));
                object.insert("contentBlockDelta", JsonValue::Object(members));
            }
            Self::ContentBlockStop {
                content_block_index,
            } => {
                object.insert(
                    "contentBlockStop",
                    object_of([("contentBlockIndex", JsonValue::from(*content_block_index))]),
                );
            }
            Self::MessageStop { stop_reason } => {
                let mut members = JsonObject::new();
                if let Some(reason) = stop_reason {
                    members.insert("stopReason", JsonValue::from(reason.clone()));
                }
                object.insert("messageStop", JsonValue::Object(members));
            }
            Self::Metadata { usage } => {
                let mut members = JsonObject::new();
                if let Some(usage) = usage {
                    members.insert("usage", usage.to_json());
                }
                object.insert("metadata", JsonValue::Object(members));
            }
        }
        object
    }

    /// The `event` name of the union member, which is the frame's `:event-type`.
    #[must_use]
    pub fn member_name(&self) -> &'static str {
        match self {
            Self::MessageStart { .. } => "messageStart",
            Self::ContentBlockStart { .. } => "contentBlockStart",
            Self::ContentBlockDelta { .. } => "contentBlockDelta",
            Self::ContentBlockStop { .. } => "contentBlockStop",
            Self::MessageStop { .. } => "messageStop",
            Self::Metadata { .. } => "metadata",
        }
    }
}

impl ContentBlockDelta {
    /// The delta as the SDK's item carries it, `delta` first.
    fn to_json(&self) -> JsonValue {
        let mut members = JsonObject::new();
        if let Some(text) = &self.text {
            members.insert("text", JsonValue::from(text.clone()));
        }
        if let Some(input) = &self.tool_use_input {
            members.insert(
                "toolUse",
                object_of([("input", JsonValue::from(input.clone()))]),
            );
        }
        if let Some(reasoning) = &self.reasoning {
            let mut inner = JsonObject::new();
            if let Some(text) = &reasoning.text {
                inner.insert("text", JsonValue::from(text.clone()));
            }
            if let Some(redacted) = &reasoning.redacted_content {
                inner.insert("redactedContent", JsonValue::from(base64::encode(redacted)));
            }
            if let Some(signature) = &reasoning.signature {
                inner.insert("signature", JsonValue::from(signature.clone()));
            }
            members.insert("reasoningContent", JsonValue::Object(inner));
        }
        JsonValue::Object(members)
    }
}

impl TokenUsage {
    /// The usage as the SDK's item carries it, in `TokenUsage`'s member order.
    fn to_json(&self) -> JsonValue {
        let mut members = JsonObject::new();
        if let Some(value) = self.input_tokens {
            members.insert("inputTokens", JsonValue::from(value));
        }
        if let Some(value) = self.output_tokens {
            members.insert("outputTokens", JsonValue::from(value));
        }
        if let Some(value) = self.total_tokens {
            members.insert("totalTokens", JsonValue::from(value));
        }
        if let Some(value) = self.cache_read_input_tokens {
            members.insert("cacheReadInputTokens", JsonValue::from(value));
        }
        if let Some(value) = self.cache_write_input_tokens {
            members.insert("cacheWriteInputTokens", JsonValue::from(value));
        }
        if let Some(details) = &self.cache_details {
            let details = details
                .iter()
                .map(|detail| {
                    let mut inner = JsonObject::new();
                    if let Some(ttl) = &detail.ttl {
                        inner.insert("ttl", JsonValue::from(ttl.clone()));
                    }
                    if let Some(tokens) = detail.input_tokens {
                        inner.insert("inputTokens", JsonValue::from(tokens));
                    }
                    JsonValue::Object(inner)
                })
                .collect();
            members.insert("cacheDetails", JsonValue::Array(details));
        }
        JsonValue::Object(members)
    }
}

/// What a frame turned out to be.
pub enum DecodedFrame {
    /// One union member, for the adapter's state machine and for `onProviderStreamEvent`.
    Item(StreamItem),
    /// An exception the SDK throws from inside the iterator instead of yielding it.
    Failure(StreamFailure),
}

/// A failure the stream can report, in the shape the original formats it from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamFailure {
    /// A non-2xx response. The SDK folds it into a service exception, so its name always prefixes the
    /// message.
    ///
    /// The body never surfaces as its own part of the message, even though `formatBedrockError` can
    /// compose `"<status>: <body>"`: the SDK's `$response.body` is an unread stream, so
    /// `normalizeProviderError` finds no body to add and the message is already the body's `message`.
    Service {
        /// The modelled exception name, from `x-amzn-errortype` or the SDK's `Unknown`.
        name: String,
        /// The message the SDK composed.
        message: String,
        /// The HTTP status, when the response had one.
        status: Option<u16>,
        /// The response's request id, when it carried one.
        request_id: Option<String>,
    },
    /// A modelled exception delivered as an event-stream frame: name and message, no HTTP metadata.
    Exception {
        /// The modelled exception name.
        name: String,
        /// The exception's `message` member.
        message: String,
    },
    /// An unmodelled event-stream error (`:message-type: error`), whose name is the frame's code.
    FramedError {
        /// The frame's `:error-code`.
        name: String,
        /// The frame's `:error-message`.
        message: String,
    },
    /// A transport failure: no response at all.
    Transport(String),
    /// Anything else the adapter decides itself, such as an unsupported media type.
    Message(String),
}

impl StreamFailure {
    /// The message the original's `formatBedrockError` produces.
    ///
    /// A service exception is prefixed with its readable name; anything else is not, which is what
    /// keeps a framed error's message byte-identical to what the caller saw before the prefix existed.
    #[must_use]
    pub fn formatted(&self) -> String {
        let core = self.core();
        let hint = if bedrock_capabilities::mentions_data_retention(&core) {
            format!(
                " See {} for supported data retention modes.",
                bedrock_capabilities::DATA_RETENTION_DOCS_URL
            )
        } else {
            String::new()
        };
        match self {
            Self::Service { name, .. } | Self::Exception { name, .. } => {
                format!("{}: {core}{hint}", bedrock_capabilities::error_prefix(name))
            }
            Self::FramedError { .. } | Self::Transport(_) | Self::Message(_) => {
                format!("{core}{hint}")
            }
        }
    }

    /// The message before the prefix.
    #[must_use]
    pub fn core(&self) -> String {
        match self {
            Self::Service { message, .. }
            | Self::Exception { message, .. }
            | Self::FramedError { message, .. }
            | Self::Transport(message)
            | Self::Message(message) => message.clone(),
        }
    }

    /// `$metadata.httpStatusCode`, which only a response-backed failure has.
    #[must_use]
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Service { status, .. } => *status,
            _ => None,
        }
    }

    /// The error code the diagnostic records: the SDK's `error.name`, kept only when it ends with
    /// `Exception` and is at most
    /// [`MAX_DIAGNOSTIC_VALUE_CHARS`](crate::bedrock::stream::MAX_DIAGNOSTIC_VALUE_CHARS).
    #[must_use]
    pub fn diagnostic_code(&self) -> Option<&str> {
        let name = match self {
            Self::Service { name, .. } | Self::Exception { name, .. } => name.as_str(),
            Self::FramedError { name, .. } => name.as_str(),
            Self::Transport(_) | Self::Message(_) => return None,
        };
        name.ends_with("Exception").then_some(name)
    }

    /// The request id the diagnostic records, preferring the response's own over the fallback.
    #[must_use]
    pub fn diagnostic_request_id<'a>(&'a self, fallback: Option<&'a str>) -> Option<&'a str> {
        match self {
            Self::Service {
                request_id: Some(request_id),
                ..
            } => Some(request_id),
            _ => fallback,
        }
    }
}

/// Decodes one frame into the item the adapter consumes, or the failure it throws.
///
/// `:message-type` is the discriminator: `event` is the union member named by `:event-type`, an
/// `exception` becomes the modeled exception, and `error` is the unmodelled form whose name is the
/// frame's own code.
pub fn decode_frame(frame: &Frame) -> Result<DecodedFrame, String> {
    let message_type = frame.text(":message-type").unwrap_or("event");
    match message_type {
        "exception" => {
            let code = frame.text(":exception-type").unwrap_or_default();
            let name = MODELED_EXCEPTIONS
                .iter()
                .find(|(member, _)| *member == code)
                .map_or(code, |(_, name)| name)
                .to_string();
            let body = frame.json()?;
            Ok(DecodedFrame::Failure(StreamFailure::Exception {
                name,
                message: text_member(&body, "message"),
            }))
        }
        "error" => Ok(DecodedFrame::Failure(StreamFailure::FramedError {
            name: frame.text(":error-code").unwrap_or_default().to_string(),
            message: frame.text(":error-message").unwrap_or_default().to_string(),
        })),
        _ => {
            let member = frame.text(":event-type").unwrap_or_default();
            let body = frame.json()?;
            Ok(DecodedFrame::Item(decode_item(member, &body)?))
        }
    }
}

/// One union member decoded from its JSON body.
fn decode_item(member: &str, body: &JsonValue) -> Result<StreamItem, String> {
    Ok(match member {
        "messageStart" => StreamItem::MessageStart {
            role: text_member(body, "role"),
        },
        "contentBlockStart" => StreamItem::ContentBlockStart {
            start: body.get("start").map(|start| ContentBlockStart {
                tool_use: start.get("toolUse").map(|tool_use| ToolUseStart {
                    tool_use_id: text_of(tool_use, "toolUseId"),
                    name: text_of(tool_use, "name"),
                }),
            }),
            content_block_index: index_of(body)?,
        },
        "contentBlockDelta" => StreamItem::ContentBlockDelta {
            delta: body.get("delta").map(|delta| ContentBlockDelta {
                text: text_of(delta, "text"),
                tool_use_input: delta
                    .get("toolUse")
                    .and_then(|tool_use| text_of(tool_use, "input")),
                reasoning: delta
                    .get("reasoningContent")
                    .map(|reasoning| ReasoningDelta {
                        text: text_of(reasoning, "text"),
                        signature: text_of(reasoning, "signature"),
                        redacted_content: text_of(reasoning, "redactedContent")
                            .and_then(|text| base64::decode(&text)),
                    }),
            }),
            content_block_index: index_of(body)?,
        },
        "contentBlockStop" => StreamItem::ContentBlockStop {
            content_block_index: index_of(body)?,
        },
        "messageStop" => StreamItem::MessageStop {
            stop_reason: text_of(body, "stopReason"),
        },
        "metadata" => StreamItem::Metadata {
            usage: body.get("usage").map(|usage| TokenUsage {
                input_tokens: integer_of(usage, "inputTokens"),
                output_tokens: integer_of(usage, "outputTokens"),
                total_tokens: integer_of(usage, "totalTokens"),
                cache_read_input_tokens: integer_of(usage, "cacheReadInputTokens"),
                cache_write_input_tokens: integer_of(usage, "cacheWriteInputTokens"),
                cache_details: usage.get("cacheDetails").and_then(JsonValue::as_array).map(
                    |details| {
                        details
                            .iter()
                            .map(|detail| CacheDetail {
                                ttl: text_of(detail, "ttl"),
                                input_tokens: integer_of(detail, "inputTokens"),
                            })
                            .collect()
                    },
                ),
            }),
        },
        other => return Err(format!("Unhandled ConverseStream event: {other}")),
    })
}

/// `contentBlockIndex`, which every block event carries and which the original reads with a `!`.
fn index_of(body: &JsonValue) -> Result<i64, String> {
    integer_of(body, "contentBlockIndex")
        .ok_or_else(|| "ConverseStream event is missing contentBlockIndex".to_string())
}

/// A string member.
fn text_of(value: &JsonValue, member: &str) -> Option<String> {
    value
        .get(member)
        .and_then(JsonValue::as_str)
        .map(str::to_string)
}

/// A string member, or the empty string when it is absent.
///
/// The original reads `role` and an exception's `message` with a plain property access, so an absent
/// member is `undefined`; the empty string is what reaches the comparison and the prefix lookup.
fn text_member(value: &JsonValue, member: &str) -> String {
    text_of(value, member).unwrap_or_default()
}

/// An integer member. Converse sends them as JSON numbers, so a float that is not integral is not
/// something the adapter can represent.
fn integer_of(value: &JsonValue, member: &str) -> Option<i64> {
    value
        .get(member)
        .and_then(JsonValue::as_number)
        .map(|number| {
            // Converse sends counts as JSON integers; `JsNumber` keeps them as `f64`, and the adapter only
            // ever adds and compares them.
            #[allow(clippy::cast_possible_truncation)]
            let count = number.get() as i64;
            count
        })
}

/// One open content block's stream state, keyed by the wire's `contentBlockIndex`.
///
/// Kept off the content block so it never reaches a partial message or a session record.
struct OpenBlock {
    /// Where the block landed in `output.content`, which is not the wire index.
    content_index: usize,
    /// The tool call's argument reassembly, for a tool use.
    arguments: Option<dpi_ai_core::streaming_json::ToolCallArgumentsStream>,
    /// Encrypted reasoning deltas, joined into `thinkingSignature` when the block ends.
    redacted_chunks: Vec<Vec<u8>>,
}

/// The live state of one response: the message being built and the blocks still open.
pub struct StreamState {
    /// The model, for pricing a usage record.
    model: Model,
    /// The message as it stands. Every event's `partial` is a copy of this.
    output: AssistantMessage,
    /// The open block per wire index, in the order the blocks opened.
    open_blocks: Vec<(i64, OpenBlock)>,
}

impl StreamState {
    /// A state that has received nothing.
    #[must_use]
    pub fn new(model: &Model, timestamp: JsNumber) -> Self {
        Self {
            model: model.clone(),
            output: AssistantMessage::pending(
                dpi_ai_core::Api::from(crate::bedrock::request::API),
                dpi_ai_core::ProviderId::from(model.provider.as_str().to_string()),
                model.id.clone(),
                timestamp,
            ),
            open_blocks: Vec::new(),
        }
    }

    /// The message as it stands.
    #[must_use]
    pub fn output(&self) -> &AssistantMessage {
        &self.output
    }

    /// The message as it stands, for a caller that has to add a diagnostic.
    pub fn output_mut(&mut self) -> &mut AssistantMessage {
        &mut self.output
    }

    /// Applies one item, pushing the events it produces.
    ///
    /// The order of the checks and of the pushes is the original's; a block's `*_start` event is pushed
    /// before its first delta is appended, so a recorded `text_start` carries an empty block.
    pub fn apply(&mut self, item: &StreamItem, sender: &StreamSender) -> Result<(), String> {
        match item {
            StreamItem::MessageStart { role } => {
                if role != "assistant" {
                    return Err(
                        "Unexpected assistant message start but got user message start instead"
                            .to_string(),
                    );
                }
                sender.push(AssistantMessageEvent::Start {
                    partial: self.output.clone(),
                    extra: dpi_ai_core::Extra::new(),
                });
            }
            StreamItem::ContentBlockStart {
                start,
                content_block_index,
            } => self.block_start(start.as_ref(), *content_block_index, sender),
            StreamItem::ContentBlockDelta {
                delta,
                content_block_index,
            } => self.block_delta(delta.as_ref(), *content_block_index, sender),
            StreamItem::ContentBlockStop {
                content_block_index,
            } => self.block_stop(*content_block_index, sender),
            StreamItem::MessageStop { stop_reason } => {
                self.output.raw_stop_reason = stop_reason.clone();
                let (stop_reason, error_message) =
                    bedrock_capabilities::map_stop_reason(stop_reason.as_deref());
                self.output.stop_reason = stop_reason;
                if let Some(message) = error_message {
                    self.output.error_message = Some(message);
                }
            }
            StreamItem::Metadata { usage } => {
                if let Some(usage) = usage {
                    self.apply_usage(usage);
                }
            }
        }
        Ok(())
    }

    /// `handleContentBlockStart`: only a tool use announces itself.
    fn block_start(
        &mut self,
        start: Option<&ContentBlockStart>,
        content_block_index: i64,
        sender: &StreamSender,
    ) {
        let Some(tool_use) = start.and_then(|start| start.tool_use.as_ref()) else {
            return;
        };
        self.output
            .content
            .push(AssistantContent::ToolCall(ToolCall {
                kind: dpi_ai_core::content::ToolCallKind::ToolCall,
                id: tool_use.tool_use_id.clone().unwrap_or_default(),
                name: tool_use.name.clone().unwrap_or_default(),
                arguments: JsonObject::new(),
                thought_signature: None,
                namespace: None,
                arguments_error: None,
                extra: dpi_ai_core::Extra::new(),
            }));
        let content_index = self.output.content.len() - 1;
        self.open_blocks.push((
            content_block_index,
            OpenBlock {
                content_index,
                arguments: Some(dpi_ai_core::streaming_json::ToolCallArgumentsStream::new()),
                redacted_chunks: Vec::new(),
            },
        ));
        sender.push(AssistantMessageEvent::ToolCallStart {
            content_index: index(content_index),
            partial: self.output.clone(),
            extra: dpi_ai_core::Extra::new(),
        });
    }

    /// `handleContentBlockDelta`: text, tool arguments and reasoning, each creating its block.
    fn block_delta(
        &mut self,
        delta: Option<&ContentBlockDelta>,
        content_block_index: i64,
        sender: &StreamSender,
    ) {
        let Some(delta) = delta else {
            return;
        };
        if let Some(text) = &delta.text {
            if self.open(content_block_index).is_none() {
                self.output
                    .content
                    .push(AssistantContent::Text(TextContent {
                        kind: dpi_ai_core::content::TextKind::Text,
                        text: String::new(),
                        text_signature: None,
                        extra: dpi_ai_core::Extra::new(),
                    }));
                let content_index = self.output.content.len() - 1;
                self.open_blocks.push((
                    content_block_index,
                    OpenBlock {
                        content_index,
                        arguments: None,
                        redacted_chunks: Vec::new(),
                    },
                ));
                sender.push(AssistantMessageEvent::TextStart {
                    content_index: index(content_index),
                    partial: self.output.clone(),
                    extra: dpi_ai_core::Extra::new(),
                });
            }
            let Some(open) = self.open(content_block_index) else {
                return;
            };
            let content_index = open.content_index;
            if let Some(AssistantContent::Text(block)) = self.output.content.get_mut(content_index)
            {
                block.text.push_str(text);
                sender.push(AssistantMessageEvent::TextDelta {
                    content_index: index(content_index),
                    delta: text.clone(),
                    partial: self.output.clone(),
                    extra: dpi_ai_core::Extra::new(),
                });
            }
        } else if let Some(input) = &delta.tool_use_input {
            let Some(open) = self.open_mut(content_block_index) else {
                return;
            };
            let content_index = open.content_index;
            let Some(arguments) = open.arguments.as_mut() else {
                return;
            };
            let partial_arguments = arguments.append(input);
            if let Some(AssistantContent::ToolCall(block)) =
                self.output.content.get_mut(content_index)
            {
                block.arguments = partial_arguments;
                sender.push(AssistantMessageEvent::ToolCallDelta {
                    content_index: index(content_index),
                    delta: input.clone(),
                    partial: self.output.clone(),
                    extra: dpi_ai_core::Extra::new(),
                });
            }
        } else if let Some(reasoning) = &delta.reasoning {
            if self.open(content_block_index).is_none() {
                self.output
                    .content
                    .push(AssistantContent::Thinking(ThinkingContent {
                        kind: dpi_ai_core::content::ThinkingKind::Thinking,
                        thinking: String::new(),
                        thinking_signature: Some(String::new()),
                        redacted: None,
                        extra: dpi_ai_core::Extra::new(),
                    }));
                let content_index = self.output.content.len() - 1;
                self.open_blocks.push((
                    content_block_index,
                    OpenBlock {
                        content_index,
                        arguments: None,
                        redacted_chunks: Vec::new(),
                    },
                ));
                sender.push(AssistantMessageEvent::ThinkingStart {
                    content_index: index(content_index),
                    partial: self.output.clone(),
                    extra: dpi_ai_core::Extra::new(),
                });
            }
            let Some(content_index) = self
                .open(content_block_index)
                .map(|open| open.content_index)
            else {
                return;
            };
            let redacted = match self.output.content.get(content_index) {
                Some(AssistantContent::Thinking(block)) => block.redacted == Some(true),
                _ => return,
            };
            if let Some(text) = &reasoning.text {
                if let Some(AssistantContent::Thinking(block)) =
                    self.output.content.get_mut(content_index)
                {
                    block.thinking.push_str(text);
                }
                sender.push(AssistantMessageEvent::ThinkingDelta {
                    content_index: index(content_index),
                    delta: text.clone(),
                    partial: self.output.clone(),
                    extra: dpi_ai_core::Extra::new(),
                });
            }
            // `thinkingSignature` holds either a signature or an opaque payload, never both: mixing
            // them would corrupt whichever arrived first.
            if let Some(signature) = &reasoning.signature {
                if !redacted {
                    if let Some(AssistantContent::Thinking(block)) =
                        self.output.content.get_mut(content_index)
                    {
                        let existing = block.thinking_signature.clone().unwrap_or_default();
                        block.thinking_signature = Some(existing + signature);
                    }
                }
            }
            if reasoning
                .redacted_content
                .as_ref()
                .is_some_and(|chunks| !chunks.is_empty())
            {
                if !redacted {
                    if let Some(AssistantContent::Thinking(block)) =
                        self.output.content.get_mut(content_index)
                    {
                        block.redacted = Some(true);
                        block.thinking_signature = Some(String::new());
                        block.thinking.push_str(REDACTED_THINKING_PLACEHOLDER);
                    }
                    sender.push(AssistantMessageEvent::ThinkingDelta {
                        content_index: index(content_index),
                        delta: REDACTED_THINKING_PLACEHOLDER.to_string(),
                        partial: self.output.clone(),
                        extra: dpi_ai_core::Extra::new(),
                    });
                }
                if let Some(open) = self.open_mut(content_block_index) {
                    if let Some(chunk) = &reasoning.redacted_content {
                        open.redacted_chunks.push(chunk.clone());
                    }
                }
            }
        }
    }

    /// `handleContentBlockStop`: closes the block, which is where its final text is authoritative.
    fn block_stop(&mut self, content_block_index: i64, sender: &StreamSender) {
        let Some(position) = self
            .open_blocks
            .iter()
            .position(|(wire_index, _)| *wire_index == content_block_index)
        else {
            return;
        };
        let (_, open) = self.open_blocks.remove(position);
        let content_index = open.content_index;
        match self.output.content.get(content_index) {
            Some(AssistantContent::Text(block)) => {
                sender.push(AssistantMessageEvent::TextEnd {
                    content_index: index(content_index),
                    content: block.text.clone(),
                    partial: self.output.clone(),
                    extra: dpi_ai_core::Extra::new(),
                });
            }
            Some(AssistantContent::Thinking(_)) => {
                self.flush_redacted_content(&open);
                let Some(AssistantContent::Thinking(block)) =
                    self.output.content.get(content_index)
                else {
                    return;
                };
                sender.push(AssistantMessageEvent::ThinkingEnd {
                    content_index: index(content_index),
                    content: block.thinking.clone(),
                    partial: self.output.clone(),
                    extra: dpi_ai_core::Extra::new(),
                });
            }
            Some(AssistantContent::ToolCall(_)) => {
                let finished = open
                    .arguments
                    .as_ref()
                    .map(dpi_ai_core::streaming_json::ToolCallArgumentsStream::finish);
                if let Some(finished) = finished {
                    if let Some(AssistantContent::ToolCall(block)) =
                        self.output.content.get_mut(content_index)
                    {
                        block.arguments = finished.arguments;
                        block.arguments_error = finished.arguments_error;
                    }
                }
                let Some(AssistantContent::ToolCall(block)) =
                    self.output.content.get(content_index)
                else {
                    return;
                };
                sender.push(AssistantMessageEvent::ToolCallEnd {
                    content_index: index(content_index),
                    tool_call: block.clone(),
                    partial: self.output.clone(),
                    extra: dpi_ai_core::Extra::new(),
                });
            }
            None => {}
        }
    }

    /// `handleMetadata`: the usage record, the 1h cache split and the cost.
    fn apply_usage(&mut self, usage: &TokenUsage) {
        let usage_out = &mut self.output.usage;
        usage_out.input = JsNumber::new(number(usage.input_tokens));
        usage_out.output = JsNumber::new(number(usage.output_tokens));
        usage_out.cache_read = JsNumber::new(number(usage.cache_read_input_tokens));
        usage_out.cache_write = JsNumber::new(number(usage.cache_write_input_tokens));
        usage_out.cache_write1h = usage.cache_details.as_ref().map(|details| {
            JsNumber::new(
                details
                    .iter()
                    .filter(|detail| detail.ttl.as_deref() == Some("1h"))
                    .map(|detail| number(detail.input_tokens))
                    .sum::<f64>(),
            )
        });
        usage_out.total_tokens = match usage.total_tokens {
            Some(total) if total != 0 => JsNumber::new(total as f64),
            _ => JsNumber::new(usage_out.input.get() + usage_out.output.get()),
        };
        calculate_cost(&self.model, usage_out);
    }

    /// `flushRedactedContent`: the joined payload becomes the block's signature.
    fn flush_redacted_content(&mut self, open: &OpenBlock) {
        if open.redacted_chunks.is_empty() {
            return;
        }
        if let Some(AssistantContent::Thinking(block)) =
            self.output.content.get_mut(open.content_index)
        {
            block.thinking_signature = Some(base64::encode(&open.redacted_chunks.concat()));
        }
    }

    /// `flushOpenBlocks`: a stream can settle without stopping a block, so the caller finalises here.
    pub fn flush_open_blocks(&mut self) {
        let open = std::mem::take(&mut self.open_blocks);
        for (_, block) in &open {
            self.flush_redacted_content(block);
        }
    }

    fn open(&self, content_block_index: i64) -> Option<&OpenBlock> {
        self.open_blocks
            .iter()
            .find(|(wire_index, _)| *wire_index == content_block_index)
            .map(|(_, open)| open)
    }

    fn open_mut(&mut self, content_block_index: i64) -> Option<&mut OpenBlock> {
        self.open_blocks
            .iter_mut()
            .find(|(wire_index, _)| *wire_index == content_block_index)
            .map(|(_, open)| open)
    }
}

/// A JS `|| 0`: an absent or zero count is zero.
fn number(value: Option<i64>) -> f64 {
    value.unwrap_or(0) as f64
}

/// A content index as the event's `contentIndex`.
fn index(content_index: usize) -> JsNumber {
    JsNumber::new(content_index as f64)
}

/// A JSON object from pairs, which keeps the written order.
fn object_of<const N: usize>(pairs: [(&str, JsonValue); N]) -> JsonValue {
    let mut members = JsonObject::new();
    for (key, value) in pairs {
        members.insert(key, value);
    }
    JsonValue::Object(members)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_usage_with_no_cache_details_has_no_one_hour_split() {
        let usage = TokenUsage::default();
        assert_eq!(usage.cache_details, None);
        let item = StreamItem::Metadata { usage: Some(usage) };
        assert_eq!(
            JsonValue::Object(item.to_json()).to_json_text(),
            r#"{"metadata":{"usage":{}}}"#
        );
    }

    #[test]
    fn a_framed_error_has_no_prefix_and_a_modeled_one_does() {
        assert_eq!(
            StreamFailure::FramedError {
                name: "ModelStreamErrorException".to_string(),
                message: "Model stream terminated unexpectedly.".to_string(),
            }
            .formatted(),
            "Model stream terminated unexpectedly."
        );
        assert_eq!(
            StreamFailure::Exception {
                name: "ThrottlingException".to_string(),
                message: "Too many requests, please wait.".to_string(),
            }
            .formatted(),
            "Throttling error: Too many requests, please wait."
        );
        assert_eq!(
            StreamFailure::Service {
                name: "ValidationException".to_string(),
                message: "data retention mode 'default' is not available".to_string(),
                status: Some(400),
                request_id: None,
            }
            .formatted(),
            concat!(
                "Validation error: data retention mode 'default' is not available",
                " See https://docs.aws.amazon.com/bedrock/latest/userguide/data-retention.html",
                " for supported data retention modes."
            )
        );
    }

    #[test]
    fn only_an_exception_name_is_a_diagnostic_code() {
        assert_eq!(
            StreamFailure::Exception {
                name: "ValidationException".to_string(),
                message: String::new(),
            }
            .diagnostic_code(),
            Some("ValidationException")
        );
        assert_eq!(
            StreamFailure::Service {
                name: "Unknown".to_string(),
                message: String::new(),
                status: Some(403),
                request_id: None,
            }
            .diagnostic_code(),
            None
        );
    }
}
