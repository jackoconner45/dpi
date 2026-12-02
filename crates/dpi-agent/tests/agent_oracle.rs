// The oracle: every observable result of this crate against the original package's, recorded by
// `tools/suites/agent.mjs`.
//
// Nothing here has a hand-written expectation. Each case carries its `input` (the prompts, the context,
// the tools, the scripted turns, the hooks) and its `record` (the events, the transcript, the tool
// calls the tools actually received, the request summaries, the counters, the termination reason).
// The test rebuilds the run from the input and compares every field of the record.
//
// How the pieces line up, which is what makes the comparison fair rather than convenient:
//
//   * **The clock is frozen** in the original (`Date.now` and `performance.now` are constants) and
//     here ([`FrozenClock`] at the same epoch), so every timestamp and every `durationMs` is compared
//     exactly.
//   * **The faux provider is scripted**, not mocked: a turn script produces the same
//     `AssistantMessageEvent` sequence the original's suite pushed, and the loop consumes it through
//     the real `StreamFn` boundary.
//   * **Events are compared as JSON**, which is the same text `JSON.stringify` wrote on the original
//     side, so a member name, an omitted optional or a number's spelling all have to match.
//   * **The tool concurrency is compared as a number**: `maxConcurrentToolCalls` is how many calls a
//     tool observed in flight at once, which is what proves parallel and sequential execution rather
//     than assuming either.
//
// Documented deviations that show up here and nowhere else:
//
//   * `tool_arguments_invalid`'s validation text is the port's, not V8's, for a schema error whose
//     message comes from `dpi-schema`. The comparison is of the whole result, and it matches because
//     the failure is a missing required member, whose text both produce identically.
//   * `proxy_http_error` records only the terminal event: the original's `streamProxy` reads the error
//     body through `response.json()`, and the port reads the same text, so both produce the server's
//     message. The event list is compared.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dpi_agent::{
    AgentContext, AgentEvent, AgentHooks, AgentLoopConfig, AgentMessage, AgentOptions, AgentState,
    AgentTool, AgentToolResult, CancelToken, EventSink, FrozenClock, HookSet, ProxyStreamOptions,
    QueueMode, StreamFn, ThinkingLevelUpdate, ToolExecution, ToolExecutionMode, ToolFailure,
    TurnDecision,
};
use dpi_ai_core::content::ToolCallKind;
use dpi_ai_core::content::UserContentBlock;
use dpi_ai_core::{
    Api, AssistantMessage, AssistantMessageEvent, AssistantMessageEventStream, Extra, JsNumber,
    JsonObject, JsonValue, Message, Model, ModelCost, ModelInputModality, ProviderId,
    SimpleStreamOptions, StopReason, StreamSender, StreamTiming, TextContent, ThinkingLevel,
    ToolCall, TranscriptContext, Usage,
};
use serde_json::{Value, json};

const FIXTURE: &str = include_str!("fixtures/agent.json");

/// The epoch the original's `Date.now` was pinned to.
const EPOCH_MS: f64 = 1_700_000_000_000.0;

fn fixture() -> Value {
    serde_json::from_str(FIXTURE).expect("the agent fixture parses")
}

// ---------------------------------------------------------------------------------------------------
// Rebuilding the input: JSON to the crate's types.
// ---------------------------------------------------------------------------------------------------

/// The faux model every recorded case used.
fn model_from(spec: &Value) -> Model {
    Model {
        model_type: None,
        id: spec
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("mock")
            .to_string(),
        name: spec
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("mock")
            .to_string(),
        api: Api::from("openai-responses"),
        provider: ProviderId::from("openai"),
        base_url: "https://example.invalid".to_string(),
        input: vec![ModelInputModality::Text],
        input_limits: None,
        cost: ModelCost::default(),
        headers: None,
        reasoning: false,
        thinking_level_map: None,
        prompt_cache: None,
        context_window: JsNumber::new(8192.0),
        max_tokens: JsNumber::new(2048.0),
        sampling_params: None,
        sampling_params_by_thinking_level: None,
        compat: None,
        extra: Extra::new(),
    }
}

/// The faux model as the suite built it.
fn model() -> Model {
    model_from(&json!({}))
}

fn object(value: &Value) -> JsonObject {
    match value {
        Value::Object(map) => map
            .iter()
            .map(|(key, value)| (key.clone(), JsonValue::from(value.clone())))
            .collect(),
        _ => JsonObject::new(),
    }
}

fn text_block(text: &str) -> UserContentBlock {
    UserContentBlock::Text(TextContent::new(text))
}

/// The argument schema the suite used for `echo`.
fn echo_schema() -> JsonObject {
    object(&json!({
        "type": "object",
        "properties": { "value": { "type": "string" } },
        "required": ["value"],
        "additionalProperties": false
    }))
}

fn stop_reason(name: &str) -> StopReason {
    match name {
        "stop" => StopReason::Stop,
        "length" => StopReason::Length,
        "toolUse" => StopReason::ToolUse,
        "error" => StopReason::Error,
        "aborted" => StopReason::Aborted,
        "deferred" => StopReason::Deferred,
        _ => StopReason::Pending,
    }
}

fn thinking_level(name: &str) -> Option<ThinkingLevel> {
    match name {
        "minimal" => Some(ThinkingLevel::Minimal),
        "low" => Some(ThinkingLevel::Low),
        "medium" => Some(ThinkingLevel::Medium),
        "high" => Some(ThinkingLevel::High),
        "xhigh" => Some(ThinkingLevel::Xhigh),
        "max" => Some(ThinkingLevel::Max),
        _ => None,
    }
}

/// A user or system message from a recorded spec.
fn message_from(spec: &Value) -> AgentMessage {
    match spec["role"].as_str().expect("a role") {
        // The suite built a user message with `content: "<text>"` or a block array, so the port must
        // reconstruct whichever it recorded: a bare string is not the same wire value as one text
        // block, and the loop passes it through unchanged.
        "user" => match &spec["content"] {
            Value::String(text) => AgentMessage::Llm(Message::User(dpi_ai_core::UserMessage {
                role: dpi_ai_core::message::UserRole::User,
                content: dpi_ai_core::message::UserContent::Text(text.clone()),
                timestamp: JsNumber::new(EPOCH_MS),
                extra: Extra::new(),
            })),
            other => {
                let blocks: Vec<UserContentBlock> = other
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .map(|item| text_block(item["text"].as_str().unwrap_or_default()))
                            .collect()
                    })
                    .unwrap_or_default();
                AgentMessage::Llm(Message::User(dpi_ai_core::UserMessage {
                    role: dpi_ai_core::message::UserRole::User,
                    content: dpi_ai_core::message::UserContent::Blocks(blocks),
                    timestamp: JsNumber::new(EPOCH_MS),
                    extra: Extra::new(),
                }))
            }
        },
        "assistant" => {
            let mut message = AssistantMessage::pending(
                Api::from("openai-responses"),
                ProviderId::from("openai"),
                "mock",
                JsNumber::new(EPOCH_MS),
            );
            message.content = spec
                .get("content")
                .and_then(Value::as_array)
                .map(|blocks| blocks.iter().filter_map(content_block).collect::<Vec<_>>())
                .unwrap_or_default();
            message.stop_reason = stop_reason(spec["stopReason"].as_str().unwrap_or("stop"));
            AgentMessage::assistant(message)
        }
        "toolResult" => AgentMessage::tool_result(dpi_ai_core::ToolResultMessage {
            role: dpi_ai_core::message::ToolResultRole::ToolResult,
            tool_call_id: spec["toolCallId"].as_str().unwrap_or_default().to_string(),
            tool_name: spec["toolName"].as_str().unwrap_or_default().to_string(),
            content: spec
                .get("content")
                .and_then(Value::as_array)
                .map(|blocks| {
                    blocks
                        .iter()
                        .map(|block| text_block(block["text"].as_str().unwrap_or_default()))
                        .collect()
                })
                .unwrap_or_default(),
            details: spec
                .get("details")
                .map(|value| JsonValue::from(value.clone())),
            usage: None,
            nested_calls: None,
            is_error: spec["isError"].as_bool().unwrap_or(false),
            timestamp: JsNumber::new(EPOCH_MS),
            duration_ms: None,
            extra: Extra::new(),
        }),
        "system" | "custom" if spec["role"] == "custom" => {
            AgentMessage::Custom(dpi_agent::CustomAgentMessage::with_data(
                spec["roleName"].as_str().unwrap_or("notification"),
                json!({
                    "text": spec["content"].as_str().unwrap_or_default(),
                    "timestamp": EPOCH_MS,
                })
                .into(),
            ))
        }
        _ => {
            let mut message = dpi_ai_core::SystemMessage {
                role: dpi_ai_core::message::SystemRole::System,
                content: dpi_ai_core::message::SystemContent::Text(
                    spec["content"].as_str().unwrap_or_default().to_string(),
                ),
                sections: None,
                tools_added: None,
                tools_removed: None,
                timestamp: JsNumber::new(EPOCH_MS),
                extra: Extra::new(),
            };
            if let Some(sections) = spec.get("sections").and_then(Value::as_object) {
                message.sections = Some(
                    sections
                        .iter()
                        .map(|(key, value)| (key.clone(), value.as_str().map(str::to_string)))
                        .collect(),
                );
            }
            AgentMessage::system(message)
        }
    }
}

/// An assistant content block from recorded JSON.
fn content_block(block: &Value) -> Option<dpi_ai_core::content::AssistantContent> {
    match block["type"].as_str()? {
        "text" => Some(dpi_ai_core::content::AssistantContent::Text(
            TextContent::new(block["text"].as_str().unwrap_or_default()),
        )),
        "toolCall" => Some(dpi_ai_core::content::AssistantContent::ToolCall(ToolCall {
            kind: ToolCallKind::ToolCall,
            id: block["id"].as_str().unwrap_or_default().to_string(),
            name: block["name"].as_str().unwrap_or_default().to_string(),
            arguments: object(&block["arguments"]),
            thought_signature: None,
            namespace: None,
            arguments_error: None,
            extra: Extra::new(),
        })),
        _ => None,
    }
}

/// The tool behaviours the suite scripted, ported one for one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Behaviour {
    Echo,
    EchoWithUpdate,
    Throw,
    ErrorResult,
    Terminate,
    WaitsForSibling,
    ReleasesSibling,
    Probe,
    Noop,
}

/// What a tool observed while it ran, which is how concurrency is proven.
#[derive(Default)]
struct Observations {
    executions: Vec<Value>,
    active: usize,
    max_active: usize,
    early_done: bool,
}

/// One scripted tool.
struct ScriptTool {
    name: String,
    label: String,
    description: String,
    parameters: JsonObject,
    behaviour: Behaviour,
    execution_mode: Option<ToolExecutionMode>,
    message: String,
    delay_ms: u64,
    shared: Arc<Mutex<Observations>>,
}

#[async_trait]
impl AgentTool for ScriptTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn label(&self) -> &str {
        &self.label
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> &JsonObject {
        &self.parameters
    }

    fn execution_mode(&self) -> Option<ToolExecutionMode> {
        self.execution_mode
    }

    async fn execute(&self, execution: ToolExecution<'_>) -> Result<AgentToolResult, ToolFailure> {
        let arguments = execution.arguments.clone();
        {
            let mut shared = self.shared.lock().expect("observations are never poisoned");
            shared.executions.push(json!({
                "toolCallId": execution.tool_call_id,
                "name": self.name,
                "arguments": arguments,
            }));
        }
        let value = arguments
            .as_object()
            .and_then(|arguments| arguments.get("value"))
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_string();
        match self.behaviour {
            Behaviour::Echo => Ok(AgentToolResult {
                content: vec![text_block(&value)],
                details: Some(JsonValue::Object({
                    let mut details = JsonObject::new();
                    match arguments
                        .as_object()
                        .and_then(|arguments| arguments.get("value"))
                    {
                        Some(value) => details.insert("value", value.clone()),
                        None => details.insert("value", JsonValue::Null),
                    }
                    details
                })),
                ..AgentToolResult::default()
            }),
            Behaviour::EchoWithUpdate => {
                if let Some(on_update) = &execution.on_update {
                    on_update(AgentToolResult {
                        content: vec![text_block("partial")],
                        details: Some(JsonValue::Object(JsonObject::from_iter([(
                            "status",
                            JsonValue::from("running"),
                        )]))),
                        ..AgentToolResult::default()
                    });
                }
                Ok(AgentToolResult {
                    content: vec![text_block(&format!("done:{value}"))],
                    details: Some(JsonValue::Object(JsonObject::from_iter([(
                        "status",
                        JsonValue::from("done"),
                    )]))),
                    ..AgentToolResult::default()
                })
            }
            Behaviour::Throw => Err(ToolFailure::new(self.message.clone())),
            Behaviour::ErrorResult => Ok(AgentToolResult {
                content: vec![text_block("bad")],
                details: Some(JsonValue::Object(JsonObject::from_iter([(
                    "partial",
                    JsonValue::Bool(true),
                )]))),
                is_error: Some(true),
                ..AgentToolResult::default()
            }),
            Behaviour::Terminate => Ok(AgentToolResult {
                content: vec![text_block(&format!("terminating:{value}"))],
                details: Some(JsonValue::Object(JsonObject::from_iter([(
                    "value",
                    JsonValue::from(value),
                )]))),
                terminate: Some(true),
                ..AgentToolResult::default()
            }),
            Behaviour::WaitsForSibling => {
                enter(&self.shared);
                loop {
                    if self.shared.lock().expect("observations").early_done {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
                leave(&self.shared);
                Ok(AgentToolResult {
                    content: vec![text_block(&format!("late:{value}"))],
                    details: Some(JsonValue::Object(JsonObject::new())),
                    ..AgentToolResult::default()
                })
            }
            Behaviour::ReleasesSibling => {
                enter(&self.shared);
                self.shared.lock().expect("observations").early_done = true;
                leave(&self.shared);
                Ok(AgentToolResult {
                    content: vec![text_block(&format!("early:{value}"))],
                    details: Some(JsonValue::Object(JsonObject::new())),
                    ..AgentToolResult::default()
                })
            }
            Behaviour::Probe => {
                enter(&self.shared);
                tokio::time::sleep(std::time::Duration::from_millis(self.delay_ms)).await;
                leave(&self.shared);
                Ok(AgentToolResult {
                    content: vec![text_block(&format!("probe:{value}"))],
                    details: Some(JsonValue::Object(JsonObject::new())),
                    ..AgentToolResult::default()
                })
            }
            Behaviour::Noop => Ok(AgentToolResult::default()),
        }
    }
}

/// Marks a call in flight and records the highest concurrency observed.
fn enter(shared: &Arc<Mutex<Observations>>) {
    let mut shared = shared.lock().expect("observations are never poisoned");
    shared.active += 1;
    shared.max_active = shared.max_active.max(shared.active);
}

/// Marks a call finished.
fn leave(shared: &Arc<Mutex<Observations>>) {
    let mut shared = shared.lock().expect("observations are never poisoned");
    shared.active -= 1;
}

fn behaviour(name: &str) -> Behaviour {
    match name {
        "echo" => Behaviour::Echo,
        "echo-with-update" => Behaviour::EchoWithUpdate,
        "throw" => Behaviour::Throw,
        "error-result" => Behaviour::ErrorResult,
        "terminate" => Behaviour::Terminate,
        "waits-for-sibling" => Behaviour::WaitsForSibling,
        "releases-sibling" => Behaviour::ReleasesSibling,
        "probe" => Behaviour::Probe,
        _ => Behaviour::Noop,
    }
}

/// The tools one case declares.
fn tools_from(spec: &Value, shared: &Arc<Mutex<Observations>>) -> Vec<Arc<dyn AgentTool>> {
    spec.as_array()
        .map(|tools| {
            tools
                .iter()
                .map(|tool| {
                    let name = tool["name"].as_str().unwrap_or_default().to_string();
                    let loose = tool.get("parameters").is_some();
                    Arc::new(ScriptTool {
                        label: tool["label"].as_str().unwrap_or(&name).to_string(),
                        description: tool["description"]
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("{name} tool")),
                        parameters: if loose {
                            object(&tool["parameters"])
                        } else {
                            echo_schema()
                        },
                        behaviour: behaviour(tool["behaviour"].as_str().unwrap_or("echo")),
                        execution_mode: match tool["executionMode"].as_str() {
                            Some("sequential") => Some(ToolExecutionMode::Sequential),
                            Some("parallel") => Some(ToolExecutionMode::Parallel),
                            _ => None,
                        },
                        message: tool["message"]
                            .as_str()
                            .unwrap_or("tool exploded")
                            .to_string(),
                        delay_ms: tool["delayMs"].as_u64().unwrap_or(2),
                        name,
                        shared: Arc::clone(shared),
                    }) as Arc<dyn AgentTool>
                })
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------------
// The scripted provider.
// ---------------------------------------------------------------------------------------------------

/// One scripted assistant response.
#[derive(Clone, Debug)]
enum Turn {
    /// A finished text response pushed as one `done`.
    Text(String),
    /// A streamed response: `start`, `text_start`, each delta, `text_end`, `done`.
    Deltas(Vec<String>),
    /// Tool calls, pushed as one `done`.
    ToolCalls {
        calls: Vec<(String, String, JsonObject)>,
        reason: String,
    },
    /// A failed response.
    Error {
        reason: String,
        message: Option<String>,
    },
}

fn turns_from(script: &Value) -> Vec<Turn> {
    script
        .as_array()
        .map(|turns| {
            turns
                .iter()
                .map(|turn| match turn["kind"].as_str().unwrap_or("text") {
                    "deltas" => Turn::Deltas(
                        turn["deltas"]
                            .as_array()
                            .map(|pieces| {
                                pieces
                                    .iter()
                                    .map(|piece| piece.as_str().unwrap_or_default().to_string())
                                    .collect()
                            })
                            .unwrap_or_default(),
                    ),
                    "toolCalls" => Turn::ToolCalls {
                        calls: turn["toolCalls"]
                            .as_array()
                            .map(|calls| {
                                calls
                                    .iter()
                                    .map(|call| {
                                        (
                                            call["id"].as_str().unwrap_or_default().to_string(),
                                            call["name"].as_str().unwrap_or_default().to_string(),
                                            object(&call["arguments"]),
                                        )
                                    })
                                    .collect()
                            })
                            .unwrap_or_default(),
                        reason: turn["reason"].as_str().unwrap_or("toolUse").to_string(),
                    },
                    "error" => Turn::Error {
                        reason: turn["reason"].as_str().unwrap_or("error").to_string(),
                        message: turn["message"].as_str().map(str::to_string),
                    },
                    // `text` and `no-partial` both push one `done` with a finished message.
                    _ => Turn::Text(turn["text"].as_str().unwrap_or_default().to_string()),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// What the provider observed about one request, recorded for comparison.
#[derive(Clone, Debug, Default)]
struct RequestRecord {
    messages: Vec<Value>,
    identity: Option<Value>,
    reasoning: Option<String>,
    api_key: Option<String>,
    model_id: String,
    context_keys: Vec<String>,
    aborted: bool,
}

fn assistant_message(
    content: Vec<dpi_ai_core::content::AssistantContent>,
    reason: StopReason,
) -> AssistantMessage {
    let mut message = AssistantMessage::pending(
        Api::from("openai-responses"),
        ProviderId::from("openai"),
        "mock",
        JsNumber::new(EPOCH_MS),
    );
    message.content = content;
    message.stop_reason = reason;
    message
}

/// Pushes one scripted turn, yielding between events.
///
/// The yields are load-bearing for fidelity: the original's `partial` is one live message object, so a
/// producer that filled a whole response before the consumer read it would make every event show the
/// final state. Awaiting between pushes makes the consumer observe each event on its own, which is what
/// a real provider produces - and what the fixture records.
async fn push_turn(sender: &StreamSender, turn: &Turn) {
    match turn {
        Turn::Text(text) => {
            sender.push(AssistantMessageEvent::Done {
                reason: dpi_ai_core::DoneReason::Stop,
                message: assistant_message(
                    vec![TextContent::new(text.clone()).into()],
                    StopReason::Stop,
                ),
                extra: Extra::new(),
            });
        }
        Turn::Deltas(pieces) => {
            let mut partial = assistant_message(Vec::new(), StopReason::Pending);
            sender.push(AssistantMessageEvent::Start {
                partial: partial.clone(),
                extra: Extra::new(),
            });
            tokio::task::yield_now().await;
            partial.content.push(TextContent::new("").into());
            sender.push(AssistantMessageEvent::TextStart {
                content_index: JsNumber::new(0.0),
                partial: partial.clone(),
                extra: Extra::new(),
            });
            tokio::task::yield_now().await;
            let mut text = String::new();
            for piece in pieces {
                text.push_str(piece);
                if let Some(dpi_ai_core::content::AssistantContent::Text(block)) =
                    partial.content.first_mut()
                {
                    block.text.push_str(piece);
                }
                sender.push(AssistantMessageEvent::TextDelta {
                    content_index: JsNumber::new(0.0),
                    delta: piece.clone(),
                    partial: partial.clone(),
                    extra: Extra::new(),
                });
                tokio::task::yield_now().await;
            }
            sender.push(AssistantMessageEvent::TextEnd {
                content_index: JsNumber::new(0.0),
                content: text.clone(),
                partial: partial.clone(),
                extra: Extra::new(),
            });
            tokio::task::yield_now().await;
            sender.push(AssistantMessageEvent::Done {
                reason: dpi_ai_core::DoneReason::Stop,
                message: assistant_message(vec![TextContent::new(text).into()], StopReason::Stop),
                extra: Extra::new(),
            });
        }
        Turn::ToolCalls { calls, reason } => {
            let content = calls
                .iter()
                .map(|(id, name, arguments)| {
                    dpi_ai_core::content::AssistantContent::ToolCall(ToolCall {
                        kind: ToolCallKind::ToolCall,
                        id: id.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                        thought_signature: None,
                        namespace: None,
                        arguments_error: None,
                        extra: Extra::new(),
                    })
                })
                .collect();
            sender.push(AssistantMessageEvent::Done {
                reason: match reason.as_str() {
                    "length" => dpi_ai_core::DoneReason::Length,
                    "stop" => dpi_ai_core::DoneReason::Stop,
                    _ => dpi_ai_core::DoneReason::ToolUse,
                },
                message: assistant_message(content, stop_reason(reason)),
                extra: Extra::new(),
            });
        }
        Turn::Error { reason, message } => {
            let mut error = assistant_message(Vec::new(), stop_reason(reason));
            error.error_message = message.clone();
            sender.push(AssistantMessageEvent::Error {
                reason: if reason == "aborted" {
                    dpi_ai_core::ErrorReason::Aborted
                } else {
                    dpi_ai_core::ErrorReason::Error
                },
                error,
                extra: Extra::new(),
            });
        }
    }
}

/// The scripted transport: answers each request from the next turn, recording what it saw.
struct ScriptedProvider {
    turns: Vec<Turn>,
    requests: Mutex<Vec<RequestRecord>>,
    calls: Mutex<usize>,
    signal: Mutex<Option<CancelToken>>,
}

#[async_trait]
impl StreamFn for ScriptedProvider {
    async fn stream(
        &self,
        model: &Model,
        context: TranscriptContext,
        options: SimpleStreamOptions,
    ) -> AssistantMessageEventStream {
        // Scoped so no guard is held across the awaits below: the guard is not `Send`.
        let call_index = {
            let mut calls = self
                .calls
                .lock()
                .expect("the call counter is never poisoned");
            *calls += 1;
            *calls
        };

        // A real transport answers an aborted request with an aborted response, and that is what ends
        // the loop; a scripted one has to do the same.
        let aborted = self
            .signal
            .lock()
            .expect("the signal slot is never poisoned")
            .as_ref()
            .is_some_and(CancelToken::is_cancelled);

        let mut record = RequestRecord {
            messages: context.messages.iter().map(summarize_message).collect(),
            identity: options
                .identity
                .as_ref()
                .map(|identity| serde_json::to_value(identity).expect("identity JSON")),
            reasoning: options.reasoning.map(|level| {
                serde_json::to_value(level)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_string))
                    .unwrap_or_default()
            }),
            api_key: options.api_key.clone(),
            model_id: model.id.clone(),
            context_keys: vec!["messages".to_string()],
            aborted,
        };

        let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
        if aborted {
            record.messages.clear();
            self.requests
                .lock()
                .expect("requests are never poisoned")
                .push(record);
            push_turn(
                &sender,
                &Turn::Error {
                    reason: "aborted".to_string(),
                    message: Some("Request aborted by user".to_string()),
                },
            )
            .await;
            sender.end(None);
            return stream;
        }

        let turn = self
            .turns
            .get(call_index - 1)
            .or_else(|| self.turns.last())
            .cloned()
            .unwrap_or(Turn::Text(String::new()));
        self.requests
            .lock()
            .expect("requests are never poisoned")
            .push(record);
        push_turn(&sender, &turn).await;
        sender.end(None);
        stream
    }
}

/// A message's role and the text it contributes, which is what the suite recorded.
fn summarize_message(message: &Message) -> Value {
    let (role, text) = match message {
        Message::System(system) => ("system", dpi_ai_core::system_content_text(&system.content)),
        Message::User(user) => (
            "user",
            match &user.content {
                dpi_ai_core::message::UserContent::Text(text) => text.clone(),
                dpi_ai_core::message::UserContent::Blocks(blocks) => blocks
                    .iter()
                    .map(|block| match block {
                        UserContentBlock::Text(content) => content.text.clone(),
                        UserContentBlock::Image(_) => "[image]".to_string(),
                    })
                    .collect(),
            },
        ),
        Message::Assistant(assistant) => (
            "assistant",
            assistant
                .content
                .iter()
                .map(|block| match block {
                    dpi_ai_core::content::AssistantContent::Text(text) => text.text.clone(),
                    dpi_ai_core::content::AssistantContent::Thinking(thinking) => {
                        format!("[thinking:{}]", thinking.thinking)
                    }
                    dpi_ai_core::content::AssistantContent::ToolCall(call) => {
                        format!("[toolCall:{}]", call.name)
                    }
                })
                .collect::<String>(),
        ),
        Message::ToolResult(result) => (
            "toolResult",
            result
                .content
                .iter()
                .map(|block| match block {
                    UserContentBlock::Text(text) => text.text.clone(),
                    UserContentBlock::Image(_) => "[image]".to_string(),
                })
                .collect::<String>(),
        ),
    };
    json!({ "role": role, "text": text })
}

// ---------------------------------------------------------------------------------------------------
// The hooks one case asks for.
// ---------------------------------------------------------------------------------------------------

/// The counters and call log a case records.
#[derive(Default)]
struct HookLog {
    steering_polls: usize,
    follow_up_polls: usize,
    finish_turn_calls: usize,
    prepare_request_calls: usize,
    prepare_next_turn_calls: usize,
    transform_context_calls: usize,
    convert_to_llm_calls: usize,
    before_tool_call_calls: usize,
    after_tool_call_calls: usize,
    calls: Vec<String>,
    steering_delivered: usize,
    follow_up_delivered: usize,
    /// Whether `finishTurn` returned `End`, which the suite recorded as its termination reason.
    finish_turn_ended: bool,
}

/// The hooks a scenario configures, ported from the suite's spec.
struct ScenarioHooks {
    spec: Value,
    log: Arc<Mutex<HookLog>>,
}

fn steering_spec(spec: &Value) -> Option<(usize, usize, usize)> {
    let steering = spec.get("steering")?;
    Some((
        steering["count"].as_u64()? as usize,
        steering["deliverTimes"].as_u64()? as usize,
        steering["afterPoll"].as_u64().unwrap_or(2) as usize,
    ))
}

fn follow_up_spec(spec: &Value) -> Option<(usize, usize)> {
    let follow_up = spec.get("followUp")?;
    Some((
        follow_up["count"].as_u64()? as usize,
        follow_up["deliverTimes"].as_u64()? as usize,
    ))
}

#[async_trait]
impl AgentHooks for ScenarioHooks {
    fn convert_to_llm(&self, messages: &[AgentMessage]) -> Vec<Message> {
        // `convertToLlm` is required in the original, so the suite always installed one and the loop
        // always calls it once per request: the count is unconditional here too.
        self.log
            .lock()
            .expect("hooks are never poisoned")
            .convert_to_llm_calls += 1;
        let drop_system = self.spec["convertToLlm"] == json!("drop-system");
        messages
            .iter()
            .filter(|message| {
                let role = message.role();
                if drop_system {
                    matches!(role, "user" | "assistant" | "toolResult")
                } else {
                    matches!(role, "system" | "user" | "assistant" | "toolResult")
                }
            })
            .filter_map(|message| message.as_message().cloned())
            .collect()
    }

    async fn transform_context(
        &self,
        messages: Vec<AgentMessage>,
        _signal: &CancelToken,
    ) -> Vec<AgentMessage> {
        if self.spec.get("transformContext").is_some() {
            self.log
                .lock()
                .expect("hooks are never poisoned")
                .transform_context_calls += 1;
        }
        if self.spec["transformContext"] == json!("last-two") {
            let skip = messages.len().saturating_sub(2);
            messages.into_iter().skip(skip).collect()
        } else {
            messages
        }
    }

    async fn get_api_key(&self, _provider: &str) -> Option<String> {
        self.spec["getApiKey"].as_str().map(str::to_string)
    }

    async fn finish_turn(
        &self,
        turn: &dpi_agent::AgentTurnContext,
        _signal: &CancelToken,
    ) -> Option<TurnDecision> {
        self.spec.get("finishTurn")?;
        let mut log = self.log.lock().expect("hooks are never poisoned");
        log.finish_turn_calls += 1;
        log.calls.push(format!(
            "finishTurn:{}:{}",
            match turn.message.stop_reason {
                StopReason::Stop => "stop",
                StopReason::ToolUse => "toolUse",
                StopReason::Length => "length",
                StopReason::Error => "error",
                StopReason::Aborted => "aborted",
                StopReason::Deferred => "deferred",
                StopReason::Pending => "pending",
            },
            turn.tool_results.len()
        ));
        match self.spec["finishTurn"].as_str() {
            Some("end") => {
                log.finish_turn_ended = true;
                Some(TurnDecision::End)
            }
            Some("continue-once") if log.finish_turn_calls == 1 => Some(TurnDecision::Continue),
            _ => None,
        }
    }

    async fn prepare_request(
        &self,
        request: &dpi_agent::PrepareRequestContext,
        _signal: &CancelToken,
    ) -> Option<dpi_agent::AgentRequestUpdate> {
        self.spec.get("prepareRequest")?;
        let mut log = self.log.lock().expect("hooks are never poisoned");
        log.prepare_request_calls += 1;
        let level = match request.thinking_level {
            None => "off".to_string(),
            Some(level) => level_name(level),
        };
        log.calls.push(format!("prepareRequest:{level}"));
        drop(log);
        if self.spec["prepareRequest"] == json!("replace-model") {
            let mut model = model();
            model.id = "replacement".to_string();
            model.name = "replacement".to_string();
            return Some(dpi_agent::AgentRequestUpdate {
                context: None,
                model: Some(model),
                thinking_level: Some(ThinkingLevelUpdate::Level(ThinkingLevel::High)),
            });
        }
        None
    }

    async fn prepare_next_turn(
        &self,
        _turn: &dpi_agent::AgentTurnContext,
        _signal: &CancelToken,
    ) -> Option<dpi_agent::AgentLoopTurnUpdate> {
        self.spec.get("prepareNextTurn")?;
        let mut log = self.log.lock().expect("hooks are never poisoned");
        log.prepare_next_turn_calls += 1;
        log.calls.push("prepareNextTurn".to_string());
        let first = log.prepare_next_turn_calls == 1;
        drop(log);
        if self.spec["prepareNextTurn"] == json!("append-system") && first {
            return Some(dpi_agent::AgentLoopTurnUpdate {
                context: None,
                messages: vec![AgentMessage::system(dpi_ai_core::SystemMessage {
                    role: dpi_ai_core::message::SystemRole::System,
                    content: dpi_ai_core::message::SystemContent::Text(
                        "updated guidance".to_string(),
                    ),
                    sections: None,
                    tools_added: None,
                    tools_removed: None,
                    timestamp: JsNumber::new(EPOCH_MS),
                    extra: Extra::new(),
                })],
                model: None,
                thinking_level: None,
            });
        }
        None
    }

    async fn get_steering_messages(&self) -> Vec<AgentMessage> {
        let Some((count, times, after_poll)) = steering_spec(&self.spec) else {
            return Vec::new();
        };
        let mut log = self.log.lock().expect("hooks are never poisoned");
        log.steering_polls += 1;
        if log.steering_delivered >= times || log.steering_polls < after_poll {
            return Vec::new();
        }
        log.steering_delivered += count;
        (1..=count)
            .map(|index| user_string(format!("steering-{index}")))
            .collect()
    }

    async fn get_follow_up_messages(&self) -> Vec<AgentMessage> {
        let Some((count, times)) = follow_up_spec(&self.spec) else {
            return Vec::new();
        };
        let mut log = self.log.lock().expect("hooks are never poisoned");
        log.follow_up_polls += 1;
        if log.follow_up_delivered >= times {
            return Vec::new();
        }
        log.follow_up_delivered += count;
        (1..=count)
            .map(|index| user_string(format!("follow-up-{index}")))
            .collect()
    }
}

fn level_name(level: ThinkingLevel) -> String {
    serde_json::to_value(level)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// The tool-call hooks a scenario configures.
struct ScenarioToolHooks {
    spec: Value,
    log: Arc<Mutex<HookLog>>,
}

#[async_trait]
impl dpi_agent::ToolCallHooks for ScenarioToolHooks {
    async fn before_tool_call(
        &self,
        context: &dpi_agent::BeforeToolCallContext,
        _signal: &CancelToken,
    ) -> Option<dpi_agent::BeforeToolCallResult> {
        self.spec.get("beforeToolCall")?;
        let mut log = self.log.lock().expect("hooks are never poisoned");
        log.before_tool_call_calls += 1;
        log.calls.push(format!("before:{}", context.tool_call.id));
        drop(log);
        match self.spec["beforeToolCall"].as_str() {
            // The loop cases block `tool-1`; the `runToolCall` cases have a single call, whose id the
            // suite did not pin, so the hook blocks whichever call it is asked about.
            Some("block-first")
                if context.tool_call.id == "tool-1"
                    || self.spec["renameToToolCall1"] == json!(true) =>
            {
                Some(dpi_agent::BeforeToolCallResult {
                    block: Some(true),
                    reason: Some("Blocked by policy".to_string()),
                    terminate: (self.spec["blockTerminate"] == json!(true)).then_some(true),
                })
            }
            Some("mutate-args") => {
                // The original mutates the validated args object in place and the tool sees that value
                // without revalidation. `JsonValue` has no interior mutability, so the replacement is a
                // whole new object in the shared slot - the same observable effect.
                let mut slot = context
                    .args
                    .lock()
                    .expect("the argument slot is never poisoned");
                *slot = JsonValue::Object(JsonObject::from_iter([(
                    "value",
                    JsonValue::from("mutated"),
                )]));
                None
            }
            _ => None,
        }
    }

    async fn after_tool_call(
        &self,
        context: &dpi_agent::AfterToolCallContext,
        _signal: &CancelToken,
    ) -> Option<dpi_agent::AfterToolCallResult> {
        self.spec.get("afterToolCall")?;
        let mut log = self.log.lock().expect("hooks are never poisoned");
        log.after_tool_call_calls += 1;
        log.calls.push(format!("after:{}", context.tool_call.id));
        drop(log);
        match self.spec["afterToolCall"].as_str() {
            Some("terminate") => Some(dpi_agent::AfterToolCallResult {
                terminate: Some(true),
                ..dpi_agent::AfterToolCallResult::default()
            }),
            Some("redact") => Some(dpi_agent::AfterToolCallResult {
                content: Some(vec![text_block("redacted")]),
                ..dpi_agent::AfterToolCallResult::default()
            }),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------------------------------
// Running a loop case.
// ---------------------------------------------------------------------------------------------------

/// A user message whose `content` is a bare string, which is the shape `buildMessage({ content })`
/// produced for the queue hooks.
fn user_string(text: impl Into<String>) -> AgentMessage {
    AgentMessage::Llm(Message::User(dpi_ai_core::UserMessage {
        role: dpi_ai_core::message::UserRole::User,
        content: dpi_ai_core::message::UserContent::Text(text.into()),
        timestamp: JsNumber::new(EPOCH_MS),
        extra: Extra::new(),
    }))
}

/// The abort points the suite supports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AbortPoint {
    None,
    OnFirstToolEnd,
    OnFirstTurnEnd,
    AfterFirstCall,
}

fn abort_point(spec: &Value) -> AbortPoint {
    if spec["abortOnFirstToolEnd"] == json!(true) {
        AbortPoint::OnFirstToolEnd
    } else if spec["abortOnFirstTurnEnd"] == json!(true) {
        AbortPoint::OnFirstTurnEnd
    } else if spec["abortAfter"].is_number() {
        AbortPoint::AfterFirstCall
    } else {
        AbortPoint::None
    }
}

/// Runs one loop scenario and returns the record fields the fixture holds.
async fn run_loop_case(input: &Value) -> Value {
    let shared = Arc::new(Mutex::new(Observations::default()));
    let tools = tools_from(input.get("tools").unwrap_or(&Value::Null), &shared);
    let prompts: Vec<AgentMessage> = input
        .get("prompts")
        .and_then(Value::as_array)
        .map(|prompts| prompts.iter().map(message_from).collect())
        .unwrap_or_default();
    let context = AgentContext {
        messages: input
            .get("contextMessages")
            .and_then(Value::as_array)
            .map(|messages| messages.iter().map(message_from).collect())
            .unwrap_or_default(),
        tools,
    };

    let log = Arc::new(Mutex::new(HookLog::default()));
    let hooks: Arc<dyn AgentHooks> = Arc::new(ScenarioHooks {
        spec: input.clone(),
        log: Arc::clone(&log),
    });
    let tool_hooks: Arc<dyn dpi_agent::ToolCallHooks> = Arc::new(ScenarioToolHooks {
        spec: input.clone(),
        log: Arc::clone(&log),
    });

    let options = SimpleStreamOptions {
        reasoning: input["reasoning"].as_str().and_then(thinking_level),
        ..SimpleStreamOptions::default()
    };
    let mut config = AgentLoopConfig::new(model(), hooks);
    config.options = options;
    config.tool_execution = match input["toolExecution"].as_str() {
        Some("sequential") => ToolExecutionMode::Sequential,
        _ => ToolExecutionMode::Parallel,
    };
    config.tool_hooks = tool_hooks;
    if let Some(identity) = input.get("identity") {
        config.identity =
            Some(serde_json::from_value(identity.clone()).expect("a recorded identity parses"));
    }

    let signal = CancelToken::new();
    let provider = Arc::new(ScriptedProvider {
        turns: turns_from(input.get("script").unwrap_or(&Value::Null)),
        requests: Mutex::new(Vec::new()),
        calls: Mutex::new(0),
        signal: Mutex::new(Some(signal.clone())),
    });
    let abort = abort_point(input);

    let clock = FrozenClock::at(EPOCH_MS);
    let events: Arc<Mutex<Vec<AgentEvent>>> = Arc::new(Mutex::new(Vec::new()));

    // An abort point that depends on an event is triggered from the sink, because the sink is where
    // the loop's progress is observable - which is also how the original's test cancelled.
    let sink = {
        let signal_for_sink = signal.clone();
        let events_for_sink = Arc::clone(&events);
        EventSink::from_fn(move |event| {
            let reached = match abort {
                AbortPoint::OnFirstToolEnd => matches!(event, AgentEvent::ToolExecutionEnd { .. }),
                AbortPoint::OnFirstTurnEnd | AbortPoint::AfterFirstCall => {
                    matches!(event, AgentEvent::TurnEnd { .. })
                }
                AbortPoint::None => false,
            };
            if reached && !signal_for_sink.is_cancelled() {
                signal_for_sink.cancel();
            }
            events_for_sink
                .lock()
                .expect("the collector is never poisoned")
                .push(event);
        })
    };
    let messages = if input["continue"] == json!(true) {
        dpi_agent::run_agent_loop_continue(
            context,
            config,
            &clock,
            &sink,
            &signal,
            provider.as_ref(),
        )
        .await
        .expect("a continuable context")
    } else {
        dpi_agent::run_agent_loop(
            prompts,
            context,
            config,
            &clock,
            &sink,
            &signal,
            provider.as_ref(),
        )
        .await
    };

    let events = events
        .lock()
        .expect("the collector is never poisoned")
        .clone();
    let requests = provider
        .requests
        .lock()
        .expect("requests are never poisoned")
        .clone();
    let log = log.lock().expect("hooks are never poisoned");

    json!({
        "events": events.iter().map(event_json).collect::<Vec<_>>(),
        "messages": messages.iter().map(agent_message_json).collect::<Vec<_>>(),
        "toolCalls": shared.lock().expect("observations").executions.clone(),
        "maxConcurrentToolCalls": shared.lock().expect("observations").max_active,
        "requests": requests.iter().map(request_json).collect::<Vec<_>>(),
        "counters": {
            "providerCalls": requests.len(),
            "steeringPolls": log.steering_polls,
            "followUpPolls": log.follow_up_polls,
            "finishTurnCalls": log.finish_turn_calls,
            "prepareRequestCalls": log.prepare_request_calls,
            "prepareNextTurnCalls": log.prepare_next_turn_calls,
            "transformContextCalls": log.transform_context_calls,
            "convertToLlmCalls": log.convert_to_llm_calls,
            "beforeToolCallCalls": log.before_tool_call_calls,
            "afterToolCallCalls": log.after_tool_call_calls,
        },
        "hookCalls": log.calls.clone(),
        "toolCallIds": {
            "start": events.iter().filter_map(|event| match event {
                AgentEvent::ToolExecutionStart { tool_call_id, .. } => Some(tool_call_id.clone()),
                _ => None,
            }).collect::<Vec<_>>(),
            "end": events.iter().filter_map(|event| match event {
                AgentEvent::ToolExecutionEnd { tool_call_id, .. } => Some(tool_call_id.clone()),
                _ => None,
            }).collect::<Vec<_>>(),
            "results": events.iter().filter_map(|event| match event {
                AgentEvent::MessageEnd { message } => message
                    .as_tool_result()
                    .map(|result| result.tool_call_id.clone()),
                _ => None,
            }).collect::<Vec<_>>(),
        },
        "termination": termination_of(&messages, log.finish_turn_ended),
        "messageRoles": messages.iter().map(AgentMessage::role).collect::<Vec<_>>(),
    })
}

/// The run's termination reason, as the suite recorded it.
///
/// `finishTurn` returning `End` is the run's own decision and takes precedence: the last assistant
/// message is still a normal `toolUse` one, so the stop reason alone cannot distinguish it.
fn termination_of(messages: &[AgentMessage], finish_ended: bool) -> &'static str {
    if finish_ended {
        return "finish-end";
    }
    let last = messages.iter().rev().find_map(AgentMessage::as_assistant);
    match last.map(|message| message.stop_reason) {
        Some(StopReason::Error) => "error",
        Some(StopReason::Aborted) => "aborted",
        _ => "queue-exhausted",
    }
}

fn request_json(record: &RequestRecord) -> Value {
    // The suite's provider recorded a full request summary for a normal call, and only
    // `{ messages: [], aborted: true }` for a call it answered as aborted - the shape a transport
    // produces when it never sends anything.
    if record.aborted {
        return json!({ "messages": [], "aborted": true });
    }
    json!({
        "messages": record.messages,
        "identity": record.identity,
        "reasoning": record.reasoning,
        "apiKey": record.api_key,
        "modelId": record.model_id,
        "contextKeys": record.context_keys,
    })
}

// ---------------------------------------------------------------------------------------------------
// Serialising this crate's values the way the original recorded them.
// ---------------------------------------------------------------------------------------------------

fn agent_message_json(message: &AgentMessage) -> Value {
    match message {
        AgentMessage::Llm(message) => message_json(message),
        AgentMessage::Custom(custom) => custom.data.clone().into(),
    }
}

fn message_json(message: &Message) -> Value {
    serde_json::to_value(message).expect("a message serialises")
}

fn event_json(event: &AgentEvent) -> Value {
    match event {
        AgentEvent::AgentStart => json!({ "type": "agent_start" }),
        AgentEvent::AgentEnd { messages } => json!({
            "type": "agent_end",
            "messages": messages.iter().map(agent_message_json).collect::<Vec<_>>(),
        }),
        AgentEvent::TurnStart => json!({ "type": "turn_start" }),
        AgentEvent::TurnEnd {
            message,
            tool_results,
        } => json!({
            "type": "turn_end",
            "message": agent_message_json(message),
            "toolResults": tool_results
                .iter()
                .map(|result| serde_json::to_value(result).expect("a tool result serialises"))
                .collect::<Vec<_>>(),
        }),
        AgentEvent::MessageStart { message } => json!({
            "type": "message_start",
            "message": agent_message_json(message),
        }),
        AgentEvent::MessageUpdate {
            message,
            assistant_message_event,
        } => json!({
            "type": "message_update",
            "message": agent_message_json(message),
            "assistantMessageEvent": assistant_message_event,
        }),
        AgentEvent::MessageEnd { message } => json!({
            "type": "message_end",
            "message": agent_message_json(message),
        }),
        AgentEvent::ToolExecutionStart {
            tool_call_id,
            tool_name,
            args,
        } => json!({
            "type": "tool_execution_start",
            "toolCallId": tool_call_id,
            "toolName": tool_name,
            "args": args,
        }),
        AgentEvent::ToolExecutionUpdate {
            tool_call_id,
            tool_name,
            partial_result,
            ..
        } => json!({
            "type": "tool_execution_update",
            "toolCallId": tool_call_id,
            "toolName": tool_name,
            "partialResult": partial_result,
        }),
        AgentEvent::ToolExecutionEnd {
            tool_call_id,
            tool_name,
            result,
            is_error,
            duration_ms,
        } => {
            let mut object = json!({
                "type": "tool_execution_end",
                "toolCallId": tool_call_id,
                "toolName": tool_name,
                "result": result,
                "isError": is_error,
            });
            // `durationMs` is optional in the original (`{...(x === undefined ? {} : ...)}`), so a call
            // that never ran omits the member rather than writing null.
            if let Some(duration) = duration_ms {
                object["durationMs"] = json!(duration);
            }
            object
        }
    }
}

// ---------------------------------------------------------------------------------------------------
// Comparing a rebuilt record against the fixture's.
// ---------------------------------------------------------------------------------------------------

/// Compares the fields a loop record holds, one at a time so a failure names the field.
fn compare_loop_records(name: &str, actual: &Value, expected: &Value) {
    for field in [
        "events",
        "messages",
        "toolCalls",
        "maxConcurrentToolCalls",
        "requests",
        "counters",
        "hookCalls",
        "toolCallIds",
        "termination",
        "messageRoles",
    ] {
        assert_eq!(
            actual.get(field),
            expected.get(field),
            "{name}: {field}\nactual: {}\nexpected: {}",
            actual.get(field).map(Value::to_string).unwrap_or_default(),
            expected
                .get(field)
                .map(Value::to_string)
                .unwrap_or_default(),
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn loop_cases_match_the_original() {
    let fixture = fixture();
    let cases = fixture["loops"].as_array().expect("loops");
    assert!(cases.len() >= 30, "every loop case is recorded");
    for case in cases {
        let name = case["name"].as_str().expect("name");
        let actual = run_loop_case(&case["input"]).await;
        compare_loop_records(name, &actual, &case["record"]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn continuation_cases_match_the_original() {
    let fixture = fixture();
    let cases = fixture["continuations"].as_array().expect("continuations");
    assert!(cases.len() >= 2, "every continuation case is recorded");
    for case in cases {
        let name = case["name"].as_str().expect("name");
        let actual = run_loop_case(&case["input"]).await;
        compare_loop_records(name, &actual, &case["record"]);
    }
}

// ---------------------------------------------------------------------------------------------------
// runToolCall.
// ---------------------------------------------------------------------------------------------------

async fn run_tool_call_case(input: &Value) -> Value {
    let shared = Arc::new(Mutex::new(Observations::default()));
    let tools = tools_from(input.get("tools").unwrap_or(&Value::Null), &shared);
    let call = &input["toolCall"];
    let tool_call = ToolCall {
        kind: ToolCallKind::ToolCall,
        id: call["id"].as_str().unwrap_or_default().to_string(),
        name: call["name"].as_str().unwrap_or_default().to_string(),
        arguments: object(&call["arguments"]),
        thought_signature: None,
        namespace: None,
        arguments_error: None,
        extra: Extra::new(),
    };
    let mut assistant = AssistantMessage::pending(
        Api::from("openai-responses"),
        ProviderId::from("openai"),
        "mock",
        JsNumber::new(EPOCH_MS),
    );
    assistant.stop_reason = StopReason::Stop;

    let log = Arc::new(Mutex::new(HookLog::default()));
    let tool_hooks: Arc<dyn dpi_agent::ToolCallHooks> = Arc::new(ScenarioToolHooks {
        spec: input.clone(),
        log: Arc::clone(&log),
    });
    let context = AgentContext::new();
    let signal = CancelToken::new();
    let clock = FrozenClock::at(EPOCH_MS);
    let updates: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let updates_for_sink = Arc::clone(&updates);
    let on_update: Option<Arc<dyn Fn(AgentToolResult) + Send + Sync>> =
        Some(Arc::new(move |partial: AgentToolResult| {
            updates_for_sink
                .lock()
                .expect("updates are never poisoned")
                .push(serde_json::to_value(&partial).expect("a result serialises"));
        }));

    // The suite's blocked case renames its tool call to `tool-1`, which the hook matches on; the
    // hook spec is applied to the call's own id otherwise.
    let outcome = dpi_agent::run_tool_call(
        tool_call,
        &tools,
        &assistant,
        &context,
        tool_hooks.as_ref(),
        &signal,
        &clock,
        on_update,
    )
    .await;
    let log = log.lock().expect("hooks are never poisoned");
    let _ = &mut assistant;
    json!({
        "outcome": serde_json::to_value(&outcome).expect("an outcome serialises"),
        "updates": updates.lock().expect("updates").clone(),
        "executions": shared.lock().expect("observations").executions.clone(),
        "maxConcurrentToolCalls": shared.lock().expect("observations").max_active,
        "hookCalls": log.calls.clone(),
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn run_tool_call_cases_match_the_original() {
    let fixture = fixture();
    let cases = fixture["toolCalls"].as_array().expect("tool call cases");
    assert!(cases.len() >= 6, "every runToolCall case is recorded");
    for case in cases {
        let name = case["name"].as_str().expect("name");
        let actual = run_tool_call_case(&case["input"]).await;
        for field in ["outcome", "updates", "executions", "hookCalls"] {
            assert_eq!(
                actual.get(field),
                case["record"].get(field),
                "{name}: {field}\nactual: {}\nexpected: {}",
                actual.get(field).map(Value::to_string).unwrap_or_default(),
                case["record"]
                    .get(field)
                    .map(Value::to_string)
                    .unwrap_or_default(),
            );
        }
    }
}

// ---------------------------------------------------------------------------------------------------
// The Agent class.
// ---------------------------------------------------------------------------------------------------

/// The Agent's hooks a scenario configures, which wrap the agent's own queues.
struct AgentCaseHooks {
    spec: Value,
    log: Arc<Mutex<HookLog>>,
}

#[async_trait]
impl AgentHooks for AgentCaseHooks {
    fn convert_to_llm(&self, messages: &[AgentMessage]) -> Vec<Message> {
        dpi_agent::default_convert_to_llm(messages)
    }

    async fn finish_turn(
        &self,
        _turn: &dpi_agent::AgentTurnContext,
        _signal: &CancelToken,
    ) -> Option<TurnDecision> {
        // Asked only when the case installed one, which is the original `AgentOptions.finishTurn`.
        let behaviour = self.spec["finishTurn"].as_str()?;
        self.log
            .lock()
            .expect("hooks are never poisoned")
            .finish_turn_calls += 1;
        match behaviour {
            "end" => Some(TurnDecision::End),
            _ => None,
        }
    }
}

async fn run_agent_case(input: &Value) -> Value {
    let shared = Arc::new(Mutex::new(Observations::default()));
    let tools = tools_from(input.get("tools").unwrap_or(&Value::Null), &shared);
    let log = Arc::new(Mutex::new(HookLog::default()));
    let hooks: Arc<dyn AgentHooks> = Arc::new(AgentCaseHooks {
        spec: input.clone(),
        log: Arc::clone(&log),
    });

    let provider = Arc::new(ScriptedProvider {
        turns: turns_from(input.get("script").unwrap_or(&Value::Null)),
        requests: Mutex::new(Vec::new()),
        calls: Mutex::new(0),
        signal: Mutex::new(None),
    });

    let steering_mode = match input["steeringMode"].as_str() {
        Some("all") => QueueMode::All,
        _ => QueueMode::OneAtATime,
    };
    let agent = dpi_agent::Agent::new(AgentOptions {
        initial_state: dpi_agent::AgentInitialState {
            system_prompt: input["systemPrompt"].as_str().map(str::to_string),
            model: Some(model()),
            thinking_level: None,
            tools,
            messages: input
                .get("messages")
                .and_then(Value::as_array)
                .map(|messages| messages.iter().map(message_from).collect())
                .unwrap_or_default(),
        },
        stream_fn: provider.clone(),
        hooks,
        tool_hooks: Arc::new(HookSet::default()),
        steering_mode,
        follow_up_mode: QueueMode::OneAtATime,
        session_id: input["sessionId"].as_str().map(str::to_string),
        clock: Arc::new(FrozenClock::at(EPOCH_MS)),
        ..AgentOptions::default()
    });

    let events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let events_for_listener = Arc::clone(&events);
    let steering_per_request = input["steeringPerRequest"]
        .as_u64()
        .map(|value| value as usize);
    let follow_up_on_start = input["followUpOnStart"] == json!(true);
    let deliver_steering = Arc::new(AtomicUsize::new(0));
    let deliver_steering_listener = Arc::clone(&deliver_steering);
    let follow_up_delivered = Arc::new(AtomicUsize::new(0));
    let follow_up_delivered_listener = Arc::clone(&follow_up_delivered);
    // The listener needs the agent to steer and follow up, and `subscribe` takes the closure by
    // value, so the agent is wrapped in an `Arc` first. That is the same shape the original's listener
    // has, where the closure captures the `Agent` it was registered on.
    let agent = Arc::new(agent);
    let agent_ref = Arc::clone(&agent);
    let _subscription = agent.subscribe(move |event, _signal| {
        let event = event.clone();
        let events = Arc::clone(&events_for_listener);
        let deliver_steering = Arc::clone(&deliver_steering_listener);
        let follow_up_delivered = Arc::clone(&follow_up_delivered_listener);
        let steering_messages = steering_per_request;
        let agent_ref = Arc::clone(&agent_ref);
        async move {
            events
                .lock()
                .expect("the event log is never poisoned")
                .push(event_json(&event));
            if follow_up_on_start
                && matches!(event, AgentEvent::AgentStart)
                && follow_up_delivered.fetch_add(1, Ordering::Relaxed) == 0
            {
                agent_ref.follow_up(user_string("follow-up"));
            }
            if let Some(count) = steering_messages {
                // The suite queued these inside its stream function, i.e. after the first request had
                // been sent but before its response finished. The first assistant `message_start` is
                // the same position in the run: too late for the loop's initial steering poll, early
                // enough for the poll that follows turn one.
                let first_assistant = matches!(
                    &event,
                    AgentEvent::MessageStart {
                        message: AgentMessage::Llm(Message::Assistant(_))
                    }
                );
                if first_assistant && deliver_steering.fetch_add(1, Ordering::Relaxed) == 0 {
                    for index in 1..=count {
                        agent_ref.steer(user_string(format!("steer-{index}")));
                    }
                }
            }
        }
    });

    let action = input["action"].as_str().unwrap_or("prompt");
    let error = match action {
        "continue" => {
            // The subscribe closure above borrows the agent, so the borrow ends before this call.
            agent
                .continue_run()
                .await
                .err()
                .map(|error| error.to_string())
        }
        "prompt-batch" => {
            let prompts: Vec<AgentMessage> = input["prompts"]
                .as_array()
                .map(|prompts| prompts.iter().map(message_from).collect())
                .unwrap_or_default();
            agent
                .prompt_messages(prompts)
                .await
                .err()
                .map(|error| error.to_string())
        }
        _ => {
            let message = message_from(&input["prompts"][0]);
            agent
                .prompt(message)
                .await
                .err()
                .map(|error| error.to_string())
        }
    };

    let state = agent.state();
    let log = log.lock().expect("hooks are never poisoned");
    json!({
        "events": events.lock().expect("the event log is never poisoned").clone(),
        "requests": provider
            .requests
            .lock()
            .expect("requests are never poisoned")
            .iter()
            .map(|record| record.messages.clone())
            .collect::<Vec<_>>(),
        "maxConcurrentToolCalls": shared.lock().expect("observations").max_active,
        "counters": {
            "providerCalls": provider.calls.lock().expect("the call counter").to_owned(),
            "finishTurnCalls": log.finish_turn_calls,
            "steeringPolls": log.steering_polls,
        },
        "error": error,
        "state": state_json(&agent, &state),
        "queued": agent
            .peek_queued_messages()
            .iter()
            .map(AgentMessage::role)
            .collect::<Vec<_>>(),
        "hasQueued": agent.has_queued_messages(),
        "termination": "completed",
    })
}

fn state_json(agent: &dpi_agent::Agent, state: &AgentState) -> Value {
    let mut object = json!({
        "messageRoles": state.messages.iter().map(AgentMessage::role).collect::<Vec<_>>(),
        "messages": state.messages.iter().map(agent_message_json).collect::<Vec<_>>(),
        "systemPrompt": state.system_prompt,
        "isStreaming": state.is_streaming,
        "pendingToolCalls": state.pending_tool_calls,
        "thinkingLevel": state
            .thinking_level
            .map(level_name)
            .unwrap_or_else(|| "off".to_string()),
        "modelId": state.model.id,
        "toolNames": agent.tools().iter().map(|tool| tool.name().to_string()).collect::<Vec<_>>(),
    });
    // `streamingMessage` and `errorMessage` are optional in the original, so `JSON.stringify` omits
    // them when unset; a Rust `None` is the same state, so the key is omitted rather than null.
    if let Some(message) = &state.streaming_message {
        object["streamingMessage"] = agent_message_json(message);
    }
    if let Some(error) = &state.error_message {
        object["errorMessage"] = json!(error);
    }
    object
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_cases_match_the_original() {
    let fixture = fixture();
    let cases = fixture["agents"].as_array().expect("agent cases");
    assert!(cases.len() >= 8, "every Agent case is recorded");
    for case in cases {
        let name = case["name"].as_str().expect("name");
        let actual = run_agent_case(&case["input"]).await;
        for field in ["events", "requests", "counters", "error", "state"] {
            assert_eq!(
                actual.get(field),
                case["record"].get(field),
                "{name}: {field}\nactual: {}\nexpected: {}",
                actual.get(field).map(Value::to_string).unwrap_or_default(),
                case["record"]
                    .get(field)
                    .map(Value::to_string)
                    .unwrap_or_default(),
            );
        }
    }
}

// ---------------------------------------------------------------------------------------------------
// streamProxy.
// ---------------------------------------------------------------------------------------------------

/// A transport that replays the recorded server-sent event text, split into the same chunks.
struct CannedTransport {
    body: String,
    status: u16,
    status_text: String,
    /// The chunk boundaries, as byte offsets; empty means one chunk.
    chunk_offsets: Vec<usize>,
}

#[async_trait]
impl dpi_agent::transport::HttpTransport for CannedTransport {
    async fn send(
        &self,
        _request: dpi_agent::transport::HttpRequest,
    ) -> Result<dpi_agent::transport::HttpResponse, dpi_agent::transport::TransportError> {
        if self.status != 200 {
            return Ok(dpi_agent::transport::HttpResponse {
                status: self.status,
                status_text: self.status_text.clone(),
                body: dpi_agent::transport::HttpResponseBody::Text(self.body.clone()),
            });
        }
        let bytes = self.body.as_bytes();
        let mut chunks = Vec::new();
        let mut start = 0;
        for offset in &self.chunk_offsets {
            chunks.push(bytes[start..*offset].to_vec());
            start = *offset;
        }
        chunks.push(bytes[start..].to_vec());
        Ok(dpi_agent::transport::HttpResponse {
            status: self.status,
            status_text: self.status_text.clone(),
            body: dpi_agent::transport::HttpResponseBody::Chunks(chunks),
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn proxy_cases_match_the_original() {
    let fixture = fixture();
    let cases = fixture["proxies"].as_array().expect("proxy cases");
    assert!(cases.len() >= 8, "every proxy case is recorded");
    for case in cases {
        let name = case["name"].as_str().expect("name");
        let input = &case["input"];
        let transport = Arc::new(CannedTransport {
            body: input["rawBody"].as_str().unwrap_or_default().to_string(),
            status: input["status"].as_u64().unwrap_or(200) as u16,
            status_text: input["statusText"].as_str().unwrap_or("OK").to_string(),
            chunk_offsets: input["chunkOffsets"]
                .as_array()
                .map(|offsets| {
                    offsets
                        .iter()
                        .filter_map(Value::as_u64)
                        .map(|value| value as usize)
                        .collect()
                })
                .unwrap_or_default(),
        });
        let model = model_from(&json!({ "id": "gpt-x" }));
        let run = dpi_agent::stream_proxy(
            transport,
            ProxyStreamOptions {
                auth_token: "test-token".to_string(),
                proxy_url: "https://proxy.example.com".to_string(),
            },
            &model,
            &TranscriptContext::empty(),
            &SimpleStreamOptions::default(),
            CancelToken::new(),
            StreamTiming::frozen(),
            EPOCH_MS,
        );
        let events = run.events();
        let clock = std::time::Instant::now();
        run.drive().await;
        assert!(
            clock.elapsed() < std::time::Duration::from_secs(5),
            "{name}: the proxy must not hang"
        );

        let mut actual_events = Vec::new();
        while let Some(event) = events.next() {
            actual_events.push(serde_json::to_value(&event).expect("an event serialises"));
        }
        let actual_result = events
            .result()
            .map(|message| serde_json::to_value(&message).expect("a message serialises"))
            .unwrap_or(Value::Null);
        if input["stripNonTerminalPartial"] == json!(true) {
            for event in &mut actual_events {
                let is_terminal = matches!(
                    event.get("type").and_then(Value::as_str),
                    Some("done" | "error")
                );
                if !is_terminal {
                    event.as_object_mut().map(|object| object.remove("partial"));
                }
            }
        }
        assert_eq!(
            json!(actual_events),
            case["record"]["events"],
            "{name}: events"
        );
        assert_eq!(actual_result, case["record"]["result"], "{name}: result");
    }
}

// ---------------------------------------------------------------------------------------------------
// The constants the run depends on.
// ---------------------------------------------------------------------------------------------------

#[test]
fn the_default_identity_is_the_recorded_one() {
    let fixture = fixture();
    let actual = serde_json::to_value(dpi_agent::default_agent_identity()).expect("identity JSON");
    assert_eq!(actual, fixture["defaultIdentity"]);
}

#[test]
fn the_frozen_clock_matches_the_recorded_epoch() {
    let fixture = fixture();
    assert_eq!(
        fixture["clock"]["epochMs"].as_f64(),
        Some(EPOCH_MS),
        "the suite pinned Date.now to this epoch"
    );
}

/// A JSON object keyed by role, so a failure in the fixture's shape is obvious.
#[test]
fn every_record_carries_its_expected_fields() {
    let fixture = fixture();
    let loops = fixture["loops"].as_array().expect("loops");
    let mut names = HashMap::new();
    for case in loops {
        let name = case["name"].as_str().expect("name").to_string();
        assert!(names.insert(name.clone(), ()).is_none(), "duplicate {name}");
        for field in ["events", "messages", "toolCalls", "requests", "termination"] {
            assert!(
                case["record"].get(field).is_some(),
                "{name}: the record has no {field}"
            );
        }
    }
}

#[test]
fn the_tool_call_kind_is_the_literal_one() {
    // A compile-and-value check that the block the loop reconstructs from the fixture is the wire
    // shape: a tool call always declares `type: "toolCall"`.
    let block = content_block(&json!({
        "type": "toolCall",
        "id": "c",
        "name": "n",
        "arguments": {}
    }))
    .expect("a tool call block");
    let message = assistant_message(vec![block], StopReason::ToolUse);
    let text = serde_json::to_string(&message).expect("a message");
    assert!(text.contains(r#""type":"toolCall""#), "{text}");
    let _ = Usage::zero();
}
