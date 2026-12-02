// The fake provider the original ships for tests: `providers/faux.ts`.
//
// A scripted test double: the caller queues assistant messages (or factories that build them from
// the request) and each `stream` call consumes one, emitting the same start/delta/end event sequence
// a real adapter would. Factories receive the call count, so one scripted response can vary per call.
//
// The valuable half is the usage estimate (`with_usage_estimate`): prompt tokens are `ceil(chars/4)`
// over `role:text` lines joined with blank lines, output tokens the same over the answer, and a
// `sessionId` (with any retention but `none`) turns the prompt into a simulated cache - the first
// call writes the whole prompt, later calls read the common prefix and write the rest, with `input`
// zeroed because every prompt token is either read or written.
//
// Deliberate differences from the original:
//
//   * Events are pushed synchronously. The original paces chunks with `tokensPerSecond` sleeps and
//     honours `signal` mid-stream; a sync push stream has no clock to sleep on, so chunking affects
//     only the delta granularity. A caller that already cancelled still gets `aborted`.
//   * Random ids come from a process counter plus the clock, not `Math.random`: the shape
//     (`tool:<...>`, `deferred:<...>`) is kept, the entropy is not.
//   * Deferred polling (`pendingFetches`, `pollAfterMs`) and `onResponse`/`onPayload` hooks are not
//     modelled: the deferred handle round-trips through `fetch_deferred`/`cancel_deferred`, which is
//     the part the `Models` deferred path exercises.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use dpi_ai_core::content::{AssistantContent, UserContentBlock};
use dpi_ai_core::message::UserContent;
use dpi_ai_core::message::{AssistantMessage, AssistantRole, DeferredHandle};
use dpi_ai_core::stream::{
    AssistantMessageEvent, AssistantMessageEventStream, DoneReason, ErrorReason, StreamTiming,
};
use dpi_ai_core::{
    JsNumber, Message, Model, StopReason, TextContent, ThinkingContent, ToolCall, Usage,
};

/// The default api a faux model serves.
pub const DEFAULT_API: &str = "faux";
/// The default provider id.
pub const DEFAULT_PROVIDER: &str = "faux";
/// The default catalog id, used when no models are given.
pub const DEFAULT_MODEL_ID: &str = "faux-1";
/// The default display name.
pub const DEFAULT_MODEL_NAME: &str = "Faux Model";
/// The endpoint faux models carry, which no request ever reaches.
pub const DEFAULT_BASE_URL: &str = "http://localhost:0";

/// `ceil(chars / 4)`, the token estimate both the prompt and the answer use.
fn estimate_tokens(text: &str) -> f64 {
    (text.len() as f64 / 4.0).ceil()
}

/// Monotonic ids in the original's `prefix:<...>` shape.
fn random_id(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}:{n}:{}", now_millis() as u64)
}

/// One model a faux provider serves, before it becomes a [`Model`].
#[derive(Clone, Debug)]
pub struct FauxModelDefinition {
    /// The catalog id.
    pub id: String,
    /// The display name; absent means the id.
    pub name: Option<String>,
    /// Whether the model reasons.
    pub reasoning: bool,
    /// Accepted input modalities (`text`, `image`).
    pub input: Vec<String>,
    /// Prices per million tokens: input, output, cacheRead, cacheWrite.
    pub cost: Option<[f64; 4]>,
    /// The context window in tokens.
    pub context_window: Option<f64>,
    /// The output token cap.
    pub max_tokens: Option<f64>,
}

/// A text block.
#[must_use]
pub fn faux_text(text: &str) -> AssistantContent {
    AssistantContent::Text(TextContent::new(text))
}

/// A thinking block.
#[must_use]
pub fn faux_thinking(thinking: &str) -> AssistantContent {
    AssistantContent::Thinking(ThinkingContent::new(thinking))
}

/// A tool-call block with a fresh id unless one is given.
#[must_use]
pub fn faux_tool_call(
    name: &str,
    arguments: dpi_ai_core::json::JsonObject,
    id: Option<&str>,
) -> AssistantContent {
    AssistantContent::ToolCall(ToolCall::new(
        id.map_or_else(|| random_id("tool"), str::to_string),
        name,
        arguments,
    ))
}

/// What an assistant message's content can be built from.
#[derive(Clone, Debug)]
pub enum FauxContent {
    /// Shorthand for one text block.
    Text(String),
    /// One block.
    One(AssistantContent),
    /// Several blocks.
    Many(Vec<AssistantContent>),
}

/// Options for [`faux_assistant_message`].
#[derive(Clone, Debug, Default)]
pub struct FauxMessageOptions {
    /// How the response ended; `stop` by default.
    pub stop_reason: Option<StopReason>,
    /// The deferred handle, for a response that is not fetched yet.
    pub deferred: Option<DeferredHandle>,
    /// What went wrong, for `error` and `aborted` stops.
    pub error_message: Option<String>,
    /// The provider response id.
    pub response_id: Option<String>,
    /// The message timestamp; absent means now.
    pub timestamp: Option<f64>,
}

/// `fauxAssistantMessage`: an assistant message with zero usage and the default api/provider/model.
#[must_use]
pub fn faux_assistant_message(
    content: FauxContent,
    options: FauxMessageOptions,
) -> AssistantMessage {
    let mut message = AssistantMessage::pending(
        dpi_ai_core::ids::Api::from(DEFAULT_API),
        dpi_ai_core::ids::ProviderId::from(DEFAULT_PROVIDER),
        DEFAULT_MODEL_ID.to_string(),
        JsNumber::new(options.timestamp.unwrap_or_else(now_millis)),
    );
    message.role = AssistantRole::Assistant;
    message.content = match content {
        FauxContent::Text(text) => vec![faux_text(&text)],
        FauxContent::One(block) => vec![block],
        FauxContent::Many(blocks) => blocks,
    };
    message.stop_reason = options.stop_reason.unwrap_or(StopReason::Stop);
    message.deferred = options.deferred;
    message.error_message = options.error_message;
    message.response_id = options.response_id;
    message
}

/// The call counters a response factory reads.
#[derive(Clone, Debug, Default)]
pub struct FauxProviderState {
    /// Streaming calls so far.
    pub call_count: u64,
    /// Deferred fetch calls so far.
    pub deferred_fetch_count: u64,
    /// Handles cancelled through `cancelDeferred`, in order.
    pub cancelled_deferred: Vec<DeferredHandle>,
}

/// One scripted response: a fixed message, or a factory that builds one from the request.
pub type FauxResponseStep =
    Arc<dyn Fn(&FauxRequest, &FauxProviderState) -> AssistantMessage + Send + Sync>;

/// What a factory observes: the transcript, the model asked for, and the session/retention options.
#[derive(Clone, Debug)]
pub struct FauxRequest {
    /// The normalised transcript.
    pub messages: Vec<Message>,
    /// The model asked for.
    pub model: Model,
    /// `sessionId`, for the simulated prompt cache.
    pub session_id: Option<String>,
    /// `cacheRetention`; `none` disables the simulated cache.
    pub cache_retention: Option<String>,
}

/// Options for [`create_faux_core`].
#[derive(Clone, Debug, Default)]
pub struct RegisterFauxProviderOptions {
    /// The api id; a fresh `faux:<...>` id by default.
    pub api: Option<String>,
    /// The provider id; `faux` by default.
    pub provider: Option<String>,
    /// The catalog; one default model by default.
    pub models: Option<Vec<FauxModelDefinition>>,
}

/// The scripted core: queued responses, state, and the stream functions.
pub struct FauxCore {
    /// The api id the models serve.
    pub api: String,
    /// The provider id.
    pub provider: String,
    /// The catalog, never empty.
    pub models: Vec<Model>,
    shared: Arc<Mutex<FauxShared>>,
}

#[derive(Default)]
struct FauxShared {
    pending: Vec<FauxResponseStep>,
    state: FauxProviderState,
    prompt_cache: HashMap<String, Vec<String>>,
}

impl FauxCore {
    /// The first model, which is what `getModel()` without an id returns.
    #[must_use]
    pub fn first_model(&self) -> &Model {
        &self.models[0]
    }

    /// The model with this id, if the catalog holds it.
    #[must_use]
    pub fn get_model(&self, id: &str) -> Option<&Model> {
        self.models.iter().find(|model| model.id == id)
    }

    /// Replace the queued responses.
    pub fn set_responses(&self, responses: Vec<FauxResponseStep>) {
        self.shared
            .lock()
            .expect("faux state is never poisoned")
            .pending = responses;
    }

    /// Append to the queued responses.
    pub fn append_responses(&self, mut responses: Vec<FauxResponseStep>) {
        self.shared
            .lock()
            .expect("faux state is never poisoned")
            .pending
            .append(&mut responses);
    }

    /// Queued responses not yet consumed.
    #[must_use]
    pub fn pending_response_count(&self) -> usize {
        self.shared
            .lock()
            .expect("faux state is never poisoned")
            .pending
            .len()
    }

    /// A snapshot of the call counters.
    #[must_use]
    pub fn state(&self) -> FauxProviderState {
        self.shared
            .lock()
            .expect("faux state is never poisoned")
            .state
            .clone()
    }
}

/// `createFauxCore`: the catalog, the queue and the state, without any provider wrapper.
#[must_use]
pub fn create_faux_core(options: RegisterFauxProviderOptions) -> Arc<FauxCore> {
    let api = options.api.unwrap_or_else(|| random_id(DEFAULT_API));
    let provider = options
        .provider
        .unwrap_or_else(|| DEFAULT_PROVIDER.to_string());
    let models = match options.models {
        Some(definitions) if !definitions.is_empty() => definitions
            .iter()
            .map(|definition| definition_to_model(definition, &api, &provider))
            .collect(),
        _ => vec![definition_to_model(
            &FauxModelDefinition {
                id: DEFAULT_MODEL_ID.to_string(),
                name: Some(DEFAULT_MODEL_NAME.to_string()),
                reasoning: false,
                input: vec!["text".to_string(), "image".to_string()],
                cost: Some([0.0, 0.0, 0.0, 0.0]),
                context_window: Some(128_000.0),
                max_tokens: Some(16_384.0),
            },
            &api,
            &provider,
        )],
    };
    Arc::new(FauxCore {
        api,
        provider,
        models,
        shared: Arc::new(Mutex::new(FauxShared::default())),
    })
}

fn definition_to_model(definition: &FauxModelDefinition, api: &str, provider: &str) -> Model {
    let cost = definition.cost.unwrap_or([0.0, 0.0, 0.0, 0.0]);
    let text = format!(
        r#"{{"id":{},"name":{},"api":{},"provider":{},"baseUrl":{},"input":{},"reasoning":{},
        "cost":{{"input":{},"output":{},"cacheRead":{},"cacheWrite":{}}},
        "contextWindow":{},"maxTokens":{}}}"#,
        json_string(&definition.id),
        json_string(definition.name.as_deref().unwrap_or(&definition.id)),
        json_string(api),
        json_string(provider),
        json_string(DEFAULT_BASE_URL),
        json_array(&definition.input),
        definition.reasoning,
        cost[0],
        cost[1],
        cost[2],
        cost[3],
        definition.context_window.unwrap_or(128_000.0),
        definition.max_tokens.unwrap_or(16_384.0),
    );
    serde_json::from_str(&text).expect("faux model parses")
}

fn json_string(value: &str) -> String {
    serde_json::to_string(value).expect("string serialises")
}

fn json_array(values: &[String]) -> String {
    let parts: Vec<String> = values.iter().map(|item| json_string(item)).collect();
    format!("[{}]", parts.join(","))
}

/// `withUsageEstimate`: prompt and answer token counts, and the simulated session cache.
///
/// The prompt is one `role:text` line per message joined with blank lines, and output tokens come
/// from the answer text alone. With a session id (and any retention but `none`), the first call
/// writes the whole prompt to the cache and later calls read the common prefix and write the rest,
/// zeroing `input` because every prompt token is either read or written.
fn with_usage_estimate(
    mut message: AssistantMessage,
    request: &FauxRequest,
    shared: &Mutex<FauxShared>,
) -> AssistantMessage {
    let prompt: Vec<String> = request
        .messages
        .iter()
        .map(|entry| format!("{}:{}", message_role(entry), message_to_text(entry)))
        .collect();
    let prompt_tokens = estimate_tokens(&prompt.join("\n\n"));
    let output_tokens = estimate_tokens(&assistant_content_to_text(&message.content));
    let mut input = prompt_tokens;
    let mut cache_read = 0.0;
    let mut cache_write = 0.0;
    if request.session_id.is_some() && request.cache_retention.as_deref() != Some("none") {
        let session_id = request.session_id.as_deref().expect("checked");
        let mut guard = shared.lock().expect("faux state is never poisoned");
        match guard.prompt_cache.get(session_id) {
            Some(previous) => {
                let previous = previous.clone();
                let cached_chars = common_prompt_prefix_length(&previous, &prompt) as f64;
                cache_read = (cached_chars / 4.0).ceil();
                cache_write = (prompt_tokens - cache_read).max(0.0);
            }
            None => {
                cache_write = prompt_tokens;
            }
        }
        input = 0.0;
        guard.prompt_cache.insert(session_id.to_string(), prompt);
    }
    message.usage = Usage {
        input: JsNumber::new(input),
        output: JsNumber::new(output_tokens),
        cache_read: JsNumber::new(cache_read),
        cache_write: JsNumber::new(cache_write),
        cache_write1h: None,
        reasoning: None,
        total_tokens: JsNumber::new(input + output_tokens + cache_read + cache_write),
        cost: Default::default(),
        extra: Default::default(),
    };
    message
}

fn message_role(message: &Message) -> &'static str {
    match message {
        Message::System(_) => "system",
        Message::User(_) => "user",
        Message::Assistant(_) => "assistant",
        Message::ToolResult(_) => "toolResult",
    }
}

fn message_to_text(message: &Message) -> String {
    match message {
        Message::System(system) => dpi_ai_core::system_message_text(system),
        Message::User(user) => match &user.content {
            UserContent::Text(text) => text.clone(),
            UserContent::Blocks(blocks) => blocks
                .iter()
                .map(|block| match block {
                    UserContentBlock::Text(text) => text.text.clone(),
                    UserContentBlock::Image(image) => {
                        format!("[image:{}:{}]", image.mime_type, image.data.len())
                    }
                })
                .collect::<Vec<_>>()
                .join("\n"),
        },
        Message::Assistant(assistant) => assistant_content_to_text(&assistant.content),
        Message::ToolResult(result) => {
            let mut parts = vec![result.tool_name.clone()];
            for block in &result.content {
                match block {
                    UserContentBlock::Text(text) => parts.push(text.text.clone()),
                    UserContentBlock::Image(image) => {
                        parts.push(format!("[image:{}:{}]", image.mime_type, image.data.len()));
                    }
                }
            }
            parts.join("\n")
        }
    }
}

fn assistant_content_to_text(content: &[AssistantContent]) -> String {
    content
        .iter()
        .map(|block| match block {
            AssistantContent::Text(text) => text.text.clone(),
            AssistantContent::Thinking(thinking) => thinking.thinking.clone(),
            AssistantContent::ToolCall(call) => format!(
                "{}:{}",
                call.name,
                dpi_ai_core::json::JsonValue::Object(call.arguments.clone()).to_json_text()
            ),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Length of the prompt text that joins `messages` with blank lines.
fn joined_length(messages: &[String], count: usize) -> usize {
    let mut length = if count > 0 { (count - 1) * 2 } else { 0 };
    for message in messages.iter().take(count) {
        length += message.len();
    }
    length
}

/// The common-prefix length over the joined prompts: whole equal messages first, then characters
/// from the first message that differs.
fn common_prompt_prefix_length(previous: &[String], current: &[String]) -> usize {
    let mut index = 0;
    while index < previous.len() && index < current.len() && previous[index] == current[index] {
        index += 1;
    }
    let rest = |messages: &[String]| {
        if index == messages.len() {
            String::new()
        } else {
            format!(
                "{}{}",
                if index > 0 { "\n\n" } else { "" },
                messages[index..].join("\n\n")
            )
        }
    };
    joined_length(previous, index) + common_prefix_length(&rest(previous), &rest(current))
}

fn common_prefix_length(first: &str, second: &str) -> usize {
    let mut length = 0;
    for (a, b) in first.chars().zip(second.chars()) {
        if a != b {
            break;
        }
        length += a.len_utf8();
    }
    length
}

/// Push one message as a start/delta/end event sequence, chunked ~12 chars per delta.
pub fn push_message_events(
    sender: &dpi_ai_core::stream::StreamSender,
    message: &AssistantMessage,
    cancelled: bool,
) {
    if cancelled {
        let mut aborted = message.clone();
        aborted.stop_reason = StopReason::Aborted;
        sender.push(AssistantMessageEvent::Error {
            reason: ErrorReason::Aborted,
            error: aborted.clone(),
            extra: Default::default(),
        });
        sender.end(Some(aborted));
        return;
    }
    if message.stop_reason == StopReason::Error || message.stop_reason == StopReason::Aborted {
        let reason = if message.stop_reason == StopReason::Aborted {
            ErrorReason::Aborted
        } else {
            ErrorReason::Error
        };
        sender.push(AssistantMessageEvent::Error {
            reason,
            error: message.clone(),
            extra: Default::default(),
        });
        sender.end(Some(message.clone()));
        return;
    }
    let mut partial = message.clone();
    partial.content = Vec::new();
    for (index, block) in message.content.iter().enumerate() {
        let content_index = JsNumber::new(index as f64);
        match block {
            AssistantContent::Text(text) => {
                partial
                    .content
                    .push(AssistantContent::Text(TextContent::new("")));
                sender.push(AssistantMessageEvent::TextStart {
                    content_index,
                    partial: partial.clone(),
                    extra: Default::default(),
                });
                for chunk in split_by_token_size(&text.text) {
                    if let Some(AssistantContent::Text(current)) = partial.content.last_mut() {
                        current.text.push_str(&chunk);
                    }
                    sender.push(AssistantMessageEvent::TextDelta {
                        content_index,
                        delta: chunk,
                        partial: partial.clone(),
                        extra: Default::default(),
                    });
                }
                sender.push(AssistantMessageEvent::TextEnd {
                    content_index,
                    content: text.text.clone(),
                    partial: partial.clone(),
                    extra: Default::default(),
                });
            }
            AssistantContent::Thinking(thinking) => {
                partial
                    .content
                    .push(AssistantContent::Thinking(ThinkingContent::new("")));
                sender.push(AssistantMessageEvent::ThinkingStart {
                    content_index,
                    partial: partial.clone(),
                    extra: Default::default(),
                });
                for chunk in split_by_token_size(&thinking.thinking) {
                    if let Some(AssistantContent::Thinking(current)) = partial.content.last_mut() {
                        current.thinking.push_str(&chunk);
                    }
                    sender.push(AssistantMessageEvent::ThinkingDelta {
                        content_index,
                        delta: chunk,
                        partial: partial.clone(),
                        extra: Default::default(),
                    });
                }
                sender.push(AssistantMessageEvent::ThinkingEnd {
                    content_index,
                    content: thinking.thinking.clone(),
                    partial: partial.clone(),
                    extra: Default::default(),
                });
            }
            AssistantContent::ToolCall(call) => {
                partial
                    .content
                    .push(AssistantContent::ToolCall(ToolCall::new(
                        "",
                        "",
                        dpi_ai_core::json::JsonObject::new(),
                    )));
                sender.push(AssistantMessageEvent::ToolCallStart {
                    content_index,
                    partial: partial.clone(),
                    extra: Default::default(),
                });
                let arguments =
                    dpi_ai_core::json::JsonValue::Object(call.arguments.clone()).to_json_text();
                for chunk in split_by_token_size(&arguments) {
                    sender.push(AssistantMessageEvent::ToolCallDelta {
                        content_index,
                        delta: chunk,
                        partial: partial.clone(),
                        extra: Default::default(),
                    });
                }
                if let Some(slot) = partial.content.last_mut() {
                    *slot = block.clone();
                }
                sender.push(AssistantMessageEvent::ToolCallEnd {
                    content_index,
                    tool_call: call.clone(),
                    partial: partial.clone(),
                    extra: Default::default(),
                });
            }
        }
    }
    let reason = DoneReason::from_stop_reason(message.stop_reason).unwrap_or(DoneReason::Stop);
    sender.push(AssistantMessageEvent::Done {
        reason,
        message: message.clone(),
        extra: Default::default(),
    });
    sender.end(Some(message.clone()));
}

fn split_by_token_size(text: &str) -> Vec<String> {
    const CHUNK: usize = 12;
    if text.is_empty() {
        return vec![String::new()];
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        current.push(ch);
        if current.len() >= CHUNK {
            chunks.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// The wall clock in milliseconds, matching `Date.now()`.
fn now_millis() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as f64)
        .unwrap_or(0.0)
}

/// A faux provider as the compat registry sees it: queued responses behind stream functions.
pub struct FauxProvider {
    /// The scripted core.
    pub core: Arc<FauxCore>,
}

impl FauxProvider {
    /// Build a faux provider from options.
    #[must_use]
    pub fn new(options: RegisterFauxProviderOptions) -> Self {
        Self {
            core: create_faux_core(options),
        }
    }

    /// `stream`: consume one queued response, or report that the queue is empty.
    pub fn stream(
        &self,
        model: &Model,
        messages: Vec<Message>,
        session_id: Option<String>,
        cache_retention: Option<String>,
        cancelled: bool,
    ) -> AssistantMessageEventStream {
        let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
        let step = {
            let mut guard = self
                .core
                .shared
                .lock()
                .expect("faux state is never poisoned");
            guard.state.call_count += 1;
            if guard.pending.is_empty() {
                None
            } else {
                Some(guard.pending.remove(0))
            }
        };
        let call_state = self.core.state();
        let request = FauxRequest {
            messages,
            model: model.clone(),
            session_id,
            cache_retention,
        };
        match step {
            Some(build) => {
                let mut message = build(&request, &call_state);
                message.api = dpi_ai_core::ids::Api::from(self.core.api.as_str());
                message.provider = dpi_ai_core::ids::ProviderId::from(self.core.provider.as_str());
                message.model = model.id.clone();
                if message.timestamp.get() == 0.0 {
                    message.timestamp = JsNumber::new(now_millis());
                }
                let message = with_usage_estimate(message, &request, &self.core.shared);
                push_message_events(&sender, &message, cancelled);
            }
            None => {
                let message = with_usage_estimate(
                    error_message(
                        &self.core.api,
                        &self.core.provider,
                        &model.id,
                        "No more faux responses queued",
                    ),
                    &request,
                    &self.core.shared,
                );
                sender.push(AssistantMessageEvent::Error {
                    reason: ErrorReason::Error,
                    error: message.clone(),
                    extra: Default::default(),
                });
                sender.end(Some(message));
            }
        }
        stream
    }

    /// Replace the queued responses.
    pub fn set_responses(&self, responses: Vec<FauxResponseStep>) {
        self.core.set_responses(responses);
    }

    /// Append to the queued responses.
    pub fn append_responses(&self, responses: Vec<FauxResponseStep>) {
        self.core.append_responses(responses);
    }

    /// Queued responses not yet consumed.
    #[must_use]
    pub fn pending_response_count(&self) -> usize {
        self.core.pending_response_count()
    }
}

fn error_message(api: &str, provider: &str, model: &str, text: &str) -> AssistantMessage {
    let mut message = AssistantMessage::pending(
        dpi_ai_core::ids::Api::from(api),
        dpi_ai_core::ids::ProviderId::from(provider),
        model.to_string(),
        JsNumber::new(now_millis()),
    );
    message.stop_reason = StopReason::Error;
    message.error_message = Some(text.to_string());
    message
}

/// A fixed scripted response.
#[must_use]
pub fn fixed_response(message: AssistantMessage) -> FauxResponseStep {
    Arc::new(move |_, _| message.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_text(text: &str) -> Message {
        Message::User(dpi_ai_core::message::UserMessage {
            role: dpi_ai_core::message::UserRole::User,
            content: UserContent::Text(text.to_string()),
            timestamp: JsNumber::new(0.0),
            extra: Default::default(),
        })
    }

    fn terminal(stream: AssistantMessageEventStream) -> AssistantMessage {
        let mut terminal = None;
        while let Some(event) = stream.next() {
            if event.is_terminal() {
                terminal = event.into_terminal_message();
            }
        }
        terminal.expect("terminal")
    }

    #[test]
    fn an_empty_queue_reports_no_more_responses() {
        let faux = FauxProvider::new(RegisterFauxProviderOptions::default());
        let model = faux.core.first_model().clone();
        let message = terminal(faux.stream(&model, vec![user_text("hi")], None, None, false));
        assert_eq!(message.stop_reason, StopReason::Error);
        assert_eq!(
            message.error_message.as_deref(),
            Some("No more faux responses queued")
        );
    }

    #[test]
    fn queued_responses_stream_as_deltas_then_done() {
        let faux = FauxProvider::new(RegisterFauxProviderOptions::default());
        faux.set_responses(vec![fixed_response(faux_assistant_message(
            FauxContent::Text("hello world, this is a longer answer".to_string()),
            FauxMessageOptions::default(),
        ))]);
        assert_eq!(faux.pending_response_count(), 1);
        let model = faux.core.first_model().clone();
        let (_sender_check, stream) = (
            (),
            faux.stream(&model, vec![user_text("hi")], None, None, false),
        );
        let mut saw_delta = false;
        let mut terminal_message = None;
        while let Some(event) = stream.next() {
            if matches!(event, AssistantMessageEvent::TextDelta { .. }) {
                saw_delta = true;
            }
            if event.is_terminal() {
                terminal_message = event.into_terminal_message();
            }
        }
        assert!(saw_delta, "chunks stream as deltas");
        let message = terminal_message.expect("terminal");
        assert_eq!(message.stop_reason, StopReason::Stop);
        assert!(message.usage.output.get() > 0.0);
        assert_eq!(faux.pending_response_count(), 0);
    }

    #[test]
    fn a_session_caches_the_common_prefix() {
        let faux = FauxProvider::new(RegisterFauxProviderOptions::default());
        let answer = || {
            fixed_response(faux_assistant_message(
                FauxContent::Text("ok".to_string()),
                FauxMessageOptions::default(),
            ))
        };
        faux.set_responses(vec![answer(), answer()]);
        let model = faux.core.first_model().clone();
        let first = terminal(faux.stream(
            &model,
            vec![user_text("same prompt")],
            Some("s".to_string()),
            None,
            false,
        ));
        assert_eq!(first.usage.input.get(), 0.0);
        assert!(first.usage.cache_write.get() > 0.0);
        let second = terminal(faux.stream(
            &model,
            vec![user_text("same prompt")],
            Some("s".to_string()),
            None,
            false,
        ));
        assert!(second.usage.cache_read.get() > 0.0);
        assert_eq!(second.usage.cache_write.get(), 0.0);
    }

    #[test]
    fn tool_calls_round_trip_through_deltas() {
        let faux = FauxProvider::new(RegisterFauxProviderOptions::default());
        let mut arguments = dpi_ai_core::json::JsonObject::new();
        arguments.insert(
            "q".to_string(),
            dpi_ai_core::json::JsonValue::String("x".to_string()),
        );
        faux.set_responses(vec![fixed_response(faux_assistant_message(
            FauxContent::One(faux_tool_call("search", arguments, Some("t1"))),
            FauxMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        ))]);
        let model = faux.core.first_model().clone();
        let message = terminal(faux.stream(&model, vec![user_text("hi")], None, None, false));
        let Some(AssistantContent::ToolCall(call)) = message.content.first() else {
            panic!("expected a tool call, got {:?}", message.content);
        };
        assert_eq!(call.name, "search");
        assert_eq!(call.id, "t1");
    }
}
