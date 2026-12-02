// The `AgentEvent` protocol: everything a consumer renders.
//
// The original declares AgentEvent as a union of eleven object literals. The variants are ported one
// for one, with the members that hold `any` in the original typed as [`JsonValue`]: `tool_execution_start.args`
// is a tool call's parsed arguments, `tool_execution_end.result` is an [`AgentToolResult`], and
// `tool_execution_update.partialResult` is one too, so those three are typed rather than opaque.
//
// The event order a consumer sees is the loop's, not this type's; [`crate::agent_loop`] documents it
// and the oracle records it.
//
// `agent_end` is always the last event of a run. Awaiting a run's settlement includes the listeners
// for it, which is [`crate::Agent`]'s business, not this type's.

use dpi_ai_core::{AssistantMessageEvent, JsonValue, ToolResultMessage};

use crate::message::AgentMessage;
use crate::tool::AgentToolResult;

/// One event of an agent run.
///
/// `agent_end` and the message-carrying events hold whole transcripts, so the variants differ in size.
/// Boxing them would put an allocation in front of every consumer read of the common case, and the
/// events are moved once and dropped; the size is the design.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum AgentEvent {
    /// The run started. Always first.
    AgentStart,
    /// The run ended. Always last, and the run's result is its `messages`.
    AgentEnd {
        /// Every message this run produced, in order.
        messages: Vec<AgentMessage>,
    },
    /// A turn started: one assistant response plus its tool calls and results.
    TurnStart,
    /// A turn ended.
    TurnEnd {
        /// The assistant message that ended the turn.
        message: AgentMessage,
        /// The tool results emitted for it, in assistant source order.
        tool_results: Vec<ToolResultMessage>,
    },
    /// A message was appended to the transcript.
    ///
    /// Emitted for system, user, assistant and tool-result messages. An assistant message gets one of
    /// these when its stream starts, so a consumer can render it while it grows.
    MessageStart {
        /// The message.
        message: AgentMessage,
    },
    /// An assistant message's stream produced a delta.
    MessageUpdate {
        /// The message so far.
        message: AgentMessage,
        /// The assistant stream event that moved it.
        assistant_message_event: AssistantMessageEvent,
    },
    /// A message is final.
    MessageEnd {
        /// The message.
        message: AgentMessage,
    },
    /// A tool call started executing.
    ToolExecutionStart {
        /// The call id.
        tool_call_id: String,
        /// The tool's name.
        tool_name: String,
        /// The parsed arguments, before validation.
        args: JsonValue,
    },
    /// A running tool reported a partial result.
    ToolExecutionUpdate {
        /// The call id.
        tool_call_id: String,
        /// The tool's name.
        tool_name: String,
        /// The parsed arguments.
        args: JsonValue,
        /// The partial result.
        partial_result: AgentToolResult,
    },
    /// A tool call finished, successfully or not.
    ToolExecutionEnd {
        /// The call id.
        tool_call_id: String,
        /// The tool's name.
        tool_name: String,
        /// The final result, after the hooks ran.
        result: AgentToolResult,
        /// Whether the result is treated as an error.
        is_error: bool,
        /// Milliseconds `execute()` took; absent when the tool did not run.
        duration_ms: Option<dpi_ai_core::JsNumber>,
    },
}

impl AgentEvent {
    /// The wire name of this event, which is what the original's `event.type` reads.
    #[must_use]
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::AgentStart => "agent_start",
            Self::AgentEnd { .. } => "agent_end",
            Self::TurnStart => "turn_start",
            Self::TurnEnd { .. } => "turn_end",
            Self::MessageStart { .. } => "message_start",
            Self::MessageUpdate { .. } => "message_update",
            Self::MessageEnd { .. } => "message_end",
            Self::ToolExecutionStart { .. } => "tool_execution_start",
            Self::ToolExecutionUpdate { .. } => "tool_execution_update",
            Self::ToolExecutionEnd { .. } => "tool_execution_end",
        }
    }
}
