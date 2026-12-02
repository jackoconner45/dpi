// The tool-call hook contexts and their results.
//
// Separate from [`crate::hooks`] because every type here is plain data: the original declares
// `BeforeToolCallContext`, `AfterToolCallContext`, `BeforeToolCallResult` and `AfterToolCallResult`
// as interfaces, and a caller that builds one for a test or for [`crate::run_tool_call`] should not
// have to reach into the trait module to do it.

use dpi_ai_core::{AssistantMessage, ImageContent, JsonValue, TextContent, Usage};

use crate::context::AgentContext;
use crate::tool::AgentToolResult;

/// The context a `beforeToolCall` hook receives.
///
/// `args` is a shared handle, not a copy: the original passes the validated arguments object itself and
/// documents that a hook may mutate it, and the tool then executes the mutated value *without*
/// revalidation (the schema was already checked). A `JsonValue` field would hand the hook a copy whose
/// changes the loop could not see, so the handle is shared and the loop reads it back after the hook.
#[derive(Clone, Debug)]
pub struct BeforeToolCallContext {
    /// The assistant message that requested the call.
    pub assistant_message: AssistantMessage,
    /// The raw call block from the assistant message's content.
    pub tool_call: dpi_ai_core::ToolCall,
    /// The validated arguments for the tool's schema, which a hook may mutate in place.
    pub args: std::sync::Arc<std::sync::Mutex<JsonValue>>,
    /// The agent context when the call was prepared.
    pub context: AgentContext,
}

/// What a `beforeToolCall` hook returns.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BeforeToolCallResult {
    /// Prevent the tool from executing; the loop emits an error result instead.
    pub block: Option<bool>,
    /// The text of that error result. Default: `"Tool execution was blocked"`.
    pub reason: Option<String>,
    /// Hint that the batch should end after this call. Only effective when every finalized result
    /// in the batch sets it.
    pub terminate: Option<bool>,
}

/// The context an `afterToolCall` hook receives.
#[derive(Clone, Debug)]
pub struct AfterToolCallContext {
    /// The assistant message that requested the call.
    pub assistant_message: AssistantMessage,
    /// The call block, with prepared arguments when the tool declared a shim.
    pub tool_call: dpi_ai_core::ToolCall,
    /// The validated arguments.
    pub args: JsonValue,
    /// The result before any override is applied.
    pub result: AgentToolResult,
    /// Whether the result is currently treated as an error.
    pub is_error: bool,
    /// The agent context when the call was finalized.
    pub context: AgentContext,
}

/// A partial override of a tool result, merged field by field.
///
/// Member semantics, from the original's doc comment: `content` replaces the content array in full,
/// `details` replaces the details value, `is_error` replaces the flag, `usage` replaces the usage,
/// `terminate` replaces the termination hint. `structured_content`, when `content` is replaced
/// without it, is *dropped*, because it may no longer match the content.
///
/// The three states of each field are real: absent keeps the executed value, and a present `null`
/// (a `Some(JsonValue::Null)` details, a `Some(None)`-shaped usage) replaces it with null. That is
/// why `details` and `structured_content` are `Option<JsonValue>` and the rest are `Option<T>`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AfterToolCallResult {
    /// Replaces the tool result's content array in full.
    pub content: Option<Vec<ContentBlock>>,
    /// Replaces the details payload.
    pub details: Option<JsonValue>,
    /// Replaces the structured content.
    pub structured_content: Option<JsonValue>,
    /// Replaces the error flag.
    pub is_error: Option<bool>,
    /// Replaces the usage.
    pub usage: Option<Usage>,
    /// Replaces the early-termination hint.
    pub terminate: Option<bool>,
}

/// `TextContent | ImageContent`, the blocks a tool result may hold.
pub type ContentBlock = dpi_ai_core::content::UserContentBlock;

#[must_use]
/// A content array from text blocks.
pub fn text_blocks(texts: &[&str]) -> Vec<ContentBlock> {
    texts
        .iter()
        .map(|text| ContentBlock::Text(TextContent::new(*text)))
        .collect()
}

#[must_use]
/// A content array from one image block.
pub fn image_blocks(images: &[ImageContent]) -> Vec<ContentBlock> {
    images.iter().cloned().map(ContentBlock::Image).collect()
}
