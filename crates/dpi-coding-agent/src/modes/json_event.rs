// The wire projection of an agent event for the JSON and RPC stdout protocols.
//
// `modes/json-event.ts` exists because a streaming assistant message is expensive to serialise once
// per delta: `message_start` carries the initial message, the deltas build it, and `message_end`
// carries the final authoritative one. So an update keeps only what cannot be rebuilt from the
// preceding events - the cumulative `usage`, and the tool call's id and name - and drops the
// cumulative snapshot.
//
// The contract is byte for byte: this is what `JSON.stringify(toJsonEvent(event))` writes, and it
// goes to a consumer that parses it. Three rules make the bytes:
//
//   * A `message_update` becomes `{ type, usage, assistantMessageEvent }` - the message itself is
//     gone, and `usage` takes its place.
//   * Its `assistantMessageEvent` loses `partial`; a `toolcall_start` also gains `id` and
//     `toolName` from the block `contentIndex` points at, because the delta that follows carries
//     only text and an id a consumer cannot otherwise know.
//   * Every other event is returned exactly as it was, so its members keep their declaration order.
//
// ## Two deviations
//
//   * **`toJsonEvent` throws; [`to_json_event`] returns the error.** The original's two `throw`s are
//     reachable: a caller can hand it an update whose message is not an assistant message, or a
//     `toolcall_start` whose index is not a tool call. A Rust caller has no exception to catch, so
//     they are [`JsonEventError`] variants carrying the original's message text.
//   * **`AgentSessionEvent` is not modelled by [`to_json_event`].** The session's event union is
//     `AgentEvent` plus session-only members (`agent_settled`, `queue_update`, `compaction_start`,
//     `entry_appended`, ...) declared in `core/agent-session.ts`. [`to_json_event`] projects
//     [`dpi_agent::AgentEvent`] alone; the session union is projected by [`to_json_session_event`],
//     which delegates the eleven agent members to it and writes the session-only ones.
//
// ## `entry_appended` carries an id, not an entry
//
// The original's event carries the whole `SessionEntry`, so its line is
// `{"type":"entry_appended","entry":{...}}`. This crate's event carries the entry's id
// ([`AgentSessionEvent::EntryAppended`]), and the store's entry view
// (`core::agent_session::seams::SessionEntry`) has no JSON projection - only the file-backed
// `session_manager::SessionEntry` does. So the line names the entry instead:
// `{"type":"entry_appended","entryId":"..."}`. A caller that has the store's line JSON must print
// `{ type, entry }` itself; the id is what the port's event can promise.

use dpi_agent::{AgentEvent, AgentMessage};
use dpi_ai_core::content::AssistantContent;
use dpi_ai_core::{AssistantMessageEvent, JsNumber, JsonObject, JsonValue};

use crate::core::agent_session::events::{
    AgentSessionEvent, CompactionResult, SummarizationSource,
};

/// Why an event cannot be projected onto the wire.
///
/// The original throws these two; each variant's text is the original's message, because that text
/// is what a caller sees.
#[derive(Clone, Debug, PartialEq)]
pub enum JsonEventError {
    /// A `message_update` whose message is not an assistant message.
    NotAssistantMessage,
    /// A `toolcall_start` whose `contentIndex` is not a tool call.
    NotAToolCall {
        /// The index into the partial message's content that failed.
        content_index: JsNumber,
    },
}

impl std::fmt::Display for JsonEventError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAssistantMessage => {
                formatter.write_str("message_update message is not an assistant message")
            }
            Self::NotAToolCall { content_index } => write!(
                formatter,
                "toolcall_start content at index {content_index} is not a tool call"
            ),
        }
    }
}

impl std::error::Error for JsonEventError {}

/// `toJsonEvent`: the wire form of one event.
///
/// The value's text, member order included, is what the original's `JSON.stringify` writes.
pub fn to_json_event(event: &AgentEvent) -> Result<JsonValue, JsonEventError> {
    let mut object = JsonObject::new();
    match event {
        AgentEvent::AgentStart => {
            object.insert("type", "agent_start");
        }
        AgentEvent::AgentEnd { messages } => {
            object.insert("type", "agent_end");
            object.insert("messages", messages_json(messages));
        }
        AgentEvent::TurnStart => {
            object.insert("type", "turn_start");
        }
        AgentEvent::TurnEnd {
            message,
            tool_results,
        } => {
            object.insert("type", "turn_end");
            object.insert("message", message_json(message));
            object.insert("toolResults", json_of(tool_results));
        }
        AgentEvent::MessageStart { message } => {
            object.insert("type", "message_start");
            object.insert("message", message_json(message));
        }
        AgentEvent::MessageUpdate {
            message,
            assistant_message_event,
        } => {
            object.insert("type", "message_update");
            object.insert("usage", message_usage(message)?);
            object.insert(
                "assistantMessageEvent",
                to_json_assistant_message_event(assistant_message_event)?,
            );
        }
        AgentEvent::MessageEnd { message } => {
            object.insert("type", "message_end");
            object.insert("message", message_json(message));
        }
        AgentEvent::ToolExecutionStart {
            tool_call_id,
            tool_name,
            args,
        } => {
            object.insert("type", "tool_execution_start");
            object.insert("toolCallId", tool_call_id.clone());
            object.insert("toolName", tool_name.clone());
            object.insert("args", args.clone());
        }
        AgentEvent::ToolExecutionUpdate {
            tool_call_id,
            tool_name,
            args,
            partial_result,
        } => {
            object.insert("type", "tool_execution_update");
            object.insert("toolCallId", tool_call_id.clone());
            object.insert("toolName", tool_name.clone());
            object.insert("args", args.clone());
            object.insert("partialResult", json_of(partial_result));
        }
        AgentEvent::ToolExecutionEnd {
            tool_call_id,
            tool_name,
            result,
            is_error,
            duration_ms,
        } => {
            object.insert("type", "tool_execution_end");
            object.insert("toolCallId", tool_call_id.clone());
            object.insert("toolName", tool_name.clone());
            object.insert("result", json_of(result));
            object.insert("isError", *is_error);
            // An absent `durationMs` is absent, not `null`: `JSON.stringify` drops an undefined
            // member, and a consumer distinguishes a tool that never ran from one that took no time.
            if let Some(duration) = duration_ms {
                object.insert("durationMs", JsonValue::Number(*duration));
            }
        }
    }
    Ok(JsonValue::Object(object))
}

/// An update's cumulative `usage`, which is the only part of the message the wire keeps.
fn message_usage(message: &AgentMessage) -> Result<JsonValue, JsonEventError> {
    match message.as_assistant() {
        Some(assistant) => Ok(json_of(&assistant.usage)),
        None => Err(JsonEventError::NotAssistantMessage),
    }
}

/// `toJsonEvent` for the session's union, which wraps the agent's events and adds session-only ones.
///
/// The original has one function taking either union; here the two are separate so a consumer of
/// agent events does not have to name session bookkeeping. The member order is the wire: every arm
/// writes declaration order, and an absent optional member is omitted rather than written as `null`.
pub fn to_json_session_event(event: &AgentSessionEvent) -> Result<JsonValue, JsonEventError> {
    let object = match event {
        AgentSessionEvent::Agent {
            event,
            parent_tool_call_id,
        } => {
            let mut projected = as_object(to_json_event(event)?);
            if let Some(parent) = parent_tool_call_id {
                projected.insert("parentToolCallId", parent.clone());
            }
            projected
        }
        AgentSessionEvent::AgentEnd(end) => {
            let mut object = JsonObject::new();
            object.insert("type", "agent_end");
            object.insert("messages", messages_json(&end.messages));
            object.insert("willRetry", end.will_retry);
            object
        }
        AgentSessionEvent::AgentSettled { aborted } => {
            let mut object = JsonObject::new();
            object.insert("type", "agent_settled");
            object.insert("aborted", *aborted);
            object
        }
        AgentSessionEvent::QueueUpdate {
            steering,
            follow_up,
        } => {
            let mut object = JsonObject::new();
            object.insert("type", "queue_update");
            object.insert("steering", json_of(steering));
            object.insert("followUp", json_of(follow_up));
            object
        }
        AgentSessionEvent::CompactionStart { reason } => {
            let mut object = JsonObject::new();
            object.insert("type", "compaction_start");
            object.insert("reason", reason.as_str());
            object
        }
        // The Rust event carries the entry's id, not the store's entry object. The wire names the id
        // rather than pretending to have a value the port does not hold.
        AgentSessionEvent::EntryAppended { entry_id } => {
            let mut object = JsonObject::new();
            object.insert("type", "entry_appended");
            object.insert("entryId", entry_id.clone());
            object
        }
        AgentSessionEvent::SessionInfoChanged { name } => {
            let mut object = JsonObject::new();
            object.insert("type", "session_info_changed");
            if let Some(name) = name {
                object.insert("name", name.clone());
            }
            object
        }
        AgentSessionEvent::ThinkingLevelChanged { level } => {
            let mut object = JsonObject::new();
            object.insert("type", "thinking_level_changed");
            object.insert("level", json_of(level));
            object
        }
        AgentSessionEvent::CompactionEnd {
            reason,
            result,
            aborted,
            will_retry,
            error_message,
        } => {
            let mut object = JsonObject::new();
            object.insert("type", "compaction_end");
            object.insert("reason", reason.as_str());
            if let Some(result) = result {
                object.insert("result", compaction_result(result));
            }
            object.insert("aborted", *aborted);
            object.insert("willRetry", *will_retry);
            if let Some(message) = error_message {
                object.insert("errorMessage", message.clone());
            }
            object
        }
        AgentSessionEvent::AutoRetryStart {
            attempt,
            max_attempts,
            delay_ms,
            error_message,
        } => {
            let mut object = JsonObject::new();
            object.insert("type", "auto_retry_start");
            object.insert("attempt", JsNumber::new(f64::from(*attempt)));
            object.insert("maxAttempts", JsNumber::new(f64::from(*max_attempts)));
            object.insert("delayMs", *delay_ms);
            object.insert("errorMessage", error_message.clone());
            object
        }
        AgentSessionEvent::AutoRetryEnd {
            success,
            attempt,
            final_error,
        } => {
            let mut object = JsonObject::new();
            object.insert("type", "auto_retry_end");
            object.insert("success", *success);
            object.insert("attempt", JsNumber::new(f64::from(*attempt)));
            if let Some(error) = final_error {
                object.insert("finalError", error.clone());
            }
            object
        }
        AgentSessionEvent::SummarizationRetryScheduled {
            attempt,
            max_attempts,
            delay_ms,
            error_message,
        } => {
            let mut object = JsonObject::new();
            object.insert("type", "summarization_retry_scheduled");
            object.insert("attempt", JsNumber::new(f64::from(*attempt)));
            object.insert("maxAttempts", JsNumber::new(f64::from(*max_attempts)));
            object.insert("delayMs", *delay_ms);
            object.insert("errorMessage", error_message.clone());
            object
        }
        AgentSessionEvent::SummarizationRetryAttemptStart { source } => {
            let mut object = JsonObject::new();
            object.insert("type", "summarization_retry_attempt_start");
            object.insert("source", source.as_str());
            if let SummarizationSource::Compaction(reason) = source {
                object.insert("reason", reason.as_str());
            }
            object
        }
        AgentSessionEvent::SummarizationRetryFinished => {
            let mut object = JsonObject::new();
            object.insert("type", "summarization_retry_finished");
            object
        }
        AgentSessionEvent::BashExecutionUpdate { id, delta } => {
            let mut object = JsonObject::new();
            object.insert("type", "bash_execution_update");
            if let Some(id) = id {
                object.insert("id", id.clone());
            }
            object.insert("delta", delta.clone());
            object
        }
    };
    Ok(JsonValue::Object(object))
}

/// A projected event as an object, to append a member to it in place.
fn as_object(value: JsonValue) -> JsonObject {
    match value {
        JsonValue::Object(object) => object,
        other => unreachable!("an event projects to an object, got {other:?}"),
    }
}

/// A compaction's result, in the member order the original writes.
fn compaction_result(result: &CompactionResult) -> JsonValue {
    let mut object = JsonObject::new();
    object.insert("summary", result.summary.clone());
    object.insert("firstKeptEntryId", result.first_kept_entry_id.clone());
    object.insert("tokensBefore", JsNumber::new(result.tokens_before));
    object.insert(
        "estimatedTokensAfter",
        JsNumber::new(result.estimated_tokens_after),
    );
    if let Some(usage) = &result.usage {
        object.insert("usage", json_of(usage));
    }
    if let Some(details) = &result.details {
        object.insert("details", details.clone());
    }
    JsonValue::Object(object)
}

/// `toJsonAssistantMessageEvent`: the delta event without `partial`, plus a `toolcall_start`'s id
/// and tool name.
pub fn to_json_assistant_message_event(
    event: &AssistantMessageEvent,
) -> Result<JsonValue, JsonEventError> {
    // `{ partial: _partial, ...deltaEvent }`: every other member keeps its place, which is why the
    // serialised object is edited rather than rebuilt variant by variant. `dpi_ai_core`'s
    // `AssistantMessageEvent` already writes the original's member order.
    let mut object = match json_of(event) {
        JsonValue::Object(object) => object,
        other => unreachable!("an assistant message event is an object, got {other:?}"),
    };
    object.remove("partial");
    if let AssistantMessageEvent::ToolCallStart {
        content_index,
        partial,
        ..
    } = event
    {
        // The block the delta will fill in. A consumer needs its id and name now, because
        // `toolcall_delta` carries text only.
        let index = content_index.get() as usize;
        let Some(AssistantContent::ToolCall(call)) = partial.content.get(index) else {
            return Err(JsonEventError::NotAToolCall {
                content_index: *content_index,
            });
        };
        object.insert("id", call.id.clone());
        object.insert("toolName", call.name.clone());
    }
    Ok(JsonValue::Object(object))
}

/// The JSON form of a serialisable member, which is how the original writes a nested object.
///
/// Parsed back through text rather than converted from `serde_json::Value`: that type keeps a map in
/// insertion order only with its optional `preserve_order` feature, and a member order change is a
/// wire difference.
fn json_of<T: serde::Serialize>(value: &T) -> JsonValue {
    let text = serde_json::to_string(value).expect("an event member serialises to JSON");
    JsonValue::parse(&text).expect("the serializer's own output is JSON")
}

/// The JSON form of one message, in the member order the original's live objects have.
///
/// A system message is the one type whose wire order is not its type order. The original builds the
/// leading message as `{ role, content, sections, timestamp }` (`agent-session.ts`) and the agent
/// loop appends `toolsAdded`/`toolsRemoved` to that same object, so JavaScript writes the timestamp
/// before the tool declarations. The `SystemMessage` type declares them the other way round because
/// that is the order the type oracle records, so the reorder belongs here, on the event path, and
/// not in the type: `JSON.stringify` order is insertion order, and this is where the insertion
/// order of the original's object is known.
fn message_json(message: &AgentMessage) -> JsonValue {
    let AgentMessage::Llm(dpi_ai_core::Message::System(_)) = message else {
        return json_of(message);
    };
    let JsonValue::Object(object) = json_of(message) else {
        return json_of(message);
    };
    let mut ordered = JsonObject::new();
    for key in ["role", "content", "sections", "timestamp"] {
        if let Some(value) = object.get(key) {
            ordered.insert(key, value.clone());
        }
    }
    for (key, value) in object.iter() {
        if !matches!(key, "role" | "content" | "sections" | "timestamp") {
            ordered.insert(key, value.clone());
        }
    }
    JsonValue::Object(ordered)
}

/// The JSON form of a message list, each message through [`message_json`].
fn messages_json(messages: &[AgentMessage]) -> JsonValue {
    JsonValue::Array(messages.iter().map(message_json).collect())
}
