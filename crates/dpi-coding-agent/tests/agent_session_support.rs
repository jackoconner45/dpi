// Test doubles for the session's seams: a scripted provider, an in-memory store, settings, a model
// catalogue, resources, a no-op compactor, and an extension runtime that records what it was asked.
//
// These are test doubles, not stubs of the real modules: each answers from data the test controls, so a
// behaviour the session gets wrong fails an assertion rather than being hidden by a default. The store is
// the real thing a session needs (a branch, a projection, an append that returns an id), and the provider
// is the same shape as `dpi-agent`'s oracle provider: a scripted list of turns, recording what it saw.
//
// ## Why this file exists rather than a fixture-driven harness
//
// The original's `test/suite/harness.ts` builds a real `SessionManager`, `SettingsManager` and
// `ModelRuntime`. Those are being ported beside this module, so a test in *this* crate cannot use them
// yet. The doubles here are what the seams are for: the session is exercised end to end, through the real
// turn loop, the real tool pipeline and the real event reduction, with only the five surrounding objects
// replaced. When the real stores land they implement the same traits, and these stay for the tests that
// want a store they can inspect.

// Shared by several test binaries, each using a subset: a helper unused by one is used by
// another, so dead-code analysis of a single binary is the wrong question.
#![allow(dead_code)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dpi_agent::{AgentMessage, AgentTool, CancelToken, StreamFn};
use dpi_ai_core::message::{SystemContent, SystemRole};
use dpi_ai_core::{
    Api, AssistantMessage, AssistantMessageEvent, AssistantMessageEventStream, DoneReason, Extra,
    JsNumber, JsonObject, JsonValue, Model, ModelThinkingLevel, ProviderId, SimpleStreamOptions,
    StopReason, StreamTiming, SystemMessage, TextContent, TranscriptContext, Usage,
};

use dpi_coding_agent::core::agent_session::compaction::CompactionCase;
use dpi_coding_agent::core::agent_session::config::{
    CompactionReason, PromptOptionsState, ResourceSnapshot,
};
use dpi_coding_agent::core::agent_session::extensions::{
    BeforeAgentStartResult, BeforeCompactResult, BeforeTreeResult, BoundaryPreviewFn,
    BoundaryResult, ExtensionRuntime, InputDecision, RegisteredCommand, ResourcePaths,
};
use dpi_coding_agent::core::agent_session::seams::{
    BranchSummarizer, BranchSummary, CompactionFailure, CompactionPreparation, CompactionSettings,
    CompactionSummary, Compactor, ContextFile, ModelCatalog, ModelRoute, ModelRouteRequest,
    ResolvedAuth, ResourceProvider, RetrySettings, SessionEntry, SessionProjection, SessionStore,
    SettingsStore, Skill, SummarizationAuth,
};
use dpi_coding_agent::core::agent_session::tools::ToolDefinition;
use dpi_coding_agent::extensions::{
    ExtensionError, ExtensionEvent, ExtensionHost, ExtensionMode, ExtensionReply,
};
use dpi_coding_agent::messages::MessageContent;

/// One scripted response.
#[derive(Clone, Debug)]
#[allow(dead_code)] // a scripted failure is a valid outcome even when no test scripts one yet
pub enum Turn {
    /// A text response that stops normally.
    Text(String),
    /// A text response that also reports the `usage` a real provider returns.
    TextWithUsage(String, dpi_ai_core::Usage),
    /// A text response whose provider usage only arrives with the final chunk, so every streamed
    /// `partial` still carries zero usage. The JSON wire must report the final usage on each
    /// `message_update`, as the original's aliased `output` object does.
    TextWithUsageAtEnd(String, dpi_ai_core::Usage),
    /// A tool call, then the loop's next request.
    ToolCalls(Vec<(String, String, JsonObject)>),
    /// A failed response with this error text.
    Error(String),
}

/// The scripted transport: answers each request from the next turn, recording what it saw.
///
/// `gate` is what makes a streaming window observable: when it is set, a request waits for the permit
/// before answering, so a test can prompt while a turn is genuinely in flight instead of describing an
/// idle session. Without it the provider answers immediately and no window exists.
pub struct ScriptedProvider {
    turns: Vec<Turn>,
    requests: Mutex<Vec<Vec<String>>>,
    /// The image blocks each request carried: request, message, then `(mimeType, base64 length)`.
    request_images: Mutex<Vec<Vec<RequestImages>>>,
    calls: AtomicUsize,
    gate: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
}

/// One message's image blocks, as `(mimeType, base64 length)`.
pub type RequestImages = Vec<(String, usize)>;

impl ScriptedProvider {
    /// A provider that answers from `turns`, repeating the last one when the list runs out.
    #[must_use]
    pub fn new(turns: Vec<Turn>) -> Arc<Self> {
        Arc::new(Self {
            turns,
            requests: Mutex::new(Vec::new()),
            request_images: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
            gate: Mutex::new(None),
        })
    }

    /// Makes every request wait until the returned gate is released, so a turn stays in flight.
    #[must_use]
    pub fn hold(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *self
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&gate));
        gate
    }

    /// The messages each request carried, as `role: text`.
    #[must_use]
    pub fn requests(&self) -> Vec<Vec<String>> {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The image blocks each request carried, per message: `(mimeType, base64 length)`.
    #[must_use]
    pub fn request_images(&self) -> Vec<Vec<RequestImages>> {
        self.request_images
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// The image blocks one message carries, `(mimeType, base64 length)`.
fn message_images(message: &dpi_ai_core::Message) -> RequestImages {
    let blocks = match message {
        dpi_ai_core::Message::User(user) => match &user.content {
            dpi_ai_core::message::UserContent::Blocks(blocks) => blocks.as_slice(),
            dpi_ai_core::message::UserContent::Text(_) => &[],
        },
        dpi_ai_core::Message::ToolResult(result) => result.content.as_slice(),
        _ => &[],
    };
    blocks
        .iter()
        .filter_map(|block| match block {
            dpi_ai_core::content::UserContentBlock::Image(image) => {
                Some((image.mime_type.clone(), image.data.len()))
            }
            dpi_ai_core::content::UserContentBlock::Text(_) => None,
        })
        .collect()
}

#[async_trait]
impl StreamFn for ScriptedProvider {
    async fn stream(
        &self,
        model: &Model,
        context: TranscriptContext,
        _options: SimpleStreamOptions,
    ) -> AssistantMessageEventStream {
        // Wait for the gate before answering, which is what holds the turn open.
        let gate = self
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(gate) = gate {
            let _permit = gate.acquire().await;
        }
        let index = self.calls.fetch_add(1, Ordering::SeqCst);
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(
                context
                    .messages
                    .iter()
                    .map(|message| format!("{}: {}", message.role(), message_text(message)))
                    .collect(),
            );
        self.request_images
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(context.messages.iter().map(message_images).collect());
        let turn = self
            .turns
            .get(index)
            .or_else(|| self.turns.last())
            .cloned()
            .unwrap_or(Turn::Text(String::new()));
        let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
        let usage_at_end = matches!(turn, Turn::TextWithUsageAtEnd(..));
        let message = match turn {
            Turn::Text(text) => {
                let mut message = assistant(&model.api, &model.provider, &model.id);
                message.content = vec![TextContent::new(text).into()];
                message.stop_reason = StopReason::Stop;
                message
            }
            Turn::TextWithUsage(text, usage) => {
                let mut message = assistant(&model.api, &model.provider, &model.id);
                message.content = vec![TextContent::new(text).into()];
                message.stop_reason = StopReason::Stop;
                message.usage = usage;
                message
            }
            Turn::TextWithUsageAtEnd(text, usage) => {
                let mut message = assistant(&model.api, &model.provider, &model.id);
                message.content = vec![TextContent::new(text).into()];
                message.stop_reason = StopReason::Stop;
                message.usage = usage;
                message
            }
            Turn::ToolCalls(calls) => {
                let mut message = assistant(&model.api, &model.provider, &model.id);
                message.content = calls
                    .into_iter()
                    .map(|(id, name, arguments)| {
                        dpi_ai_core::content::AssistantContent::ToolCall(dpi_ai_core::ToolCall {
                            kind: dpi_ai_core::content::ToolCallKind::ToolCall,
                            id,
                            name,
                            arguments,
                            thought_signature: None,
                            namespace: None,
                            arguments_error: None,
                            extra: Extra::new(),
                        })
                    })
                    .collect();
                message.stop_reason = StopReason::ToolUse;
                message
            }
            Turn::Error(text) => {
                let mut message = assistant(&model.api, &model.provider, &model.id);
                message.stop_reason = StopReason::Error;
                message.error_message = Some(text);
                message
            }
        };
        // A stream's shape, not just its result: `Start`, the block boundaries, then `Done`. The oracle
        // collapses consecutive `message_update`s, so the exact number of deltas does not matter, but a
        // stream that emitted none would record a turn with no update at all - which no provider does.
        let mut partial = message.clone();
        partial.content = Vec::new();
        partial.stop_reason = StopReason::Stop;
        if usage_at_end {
            partial.usage = Usage::zero();
        }
        sender.push(AssistantMessageEvent::Start {
            partial: partial.clone(),
            extra: Extra::new(),
        });
        for (index, block) in message.content.iter().enumerate() {
            let position = JsNumber::new(index as f64);
            match block {
                dpi_ai_core::content::AssistantContent::Text(text) => {
                    sender.push(AssistantMessageEvent::TextStart {
                        content_index: position,
                        partial: partial.clone(),
                        extra: Extra::new(),
                    });
                    partial.content.push(text.clone().into());
                    sender.push(AssistantMessageEvent::TextDelta {
                        content_index: position,
                        delta: text.text.clone(),
                        partial: partial.clone(),
                        extra: Extra::new(),
                    });
                    sender.push(AssistantMessageEvent::TextEnd {
                        content_index: position,
                        content: text.text.clone(),
                        partial: partial.clone(),
                        extra: Extra::new(),
                    });
                }
                dpi_ai_core::content::AssistantContent::Thinking(thinking) => {
                    sender.push(AssistantMessageEvent::ThinkingStart {
                        content_index: position,
                        partial: partial.clone(),
                        extra: Extra::new(),
                    });
                    partial.content.push(thinking.clone().into());
                    sender.push(AssistantMessageEvent::ThinkingEnd {
                        content_index: position,
                        content: thinking.thinking.clone(),
                        partial: partial.clone(),
                        extra: Extra::new(),
                    });
                }
                dpi_ai_core::content::AssistantContent::ToolCall(call) => {
                    sender.push(AssistantMessageEvent::ToolCallStart {
                        content_index: position,
                        partial: partial.clone(),
                        extra: Extra::new(),
                    });
                    partial.content.push(call.clone().into());
                    sender.push(AssistantMessageEvent::ToolCallEnd {
                        content_index: position,
                        tool_call: call.clone(),
                        partial: partial.clone(),
                        extra: Extra::new(),
                    });
                }
            }
        }
        sender.push(AssistantMessageEvent::Done {
            reason: match message.stop_reason {
                StopReason::ToolUse => DoneReason::ToolUse,
                StopReason::Length => DoneReason::Length,
                _ => DoneReason::Stop,
            },
            message,
            extra: Extra::new(),
        });
        sender.end(None);
        stream
    }
}

/// A pending assistant message with zero usage, the shape a scripted response starts from.
fn assistant(api: &Api, provider: &ProviderId, model: &str) -> AssistantMessage {
    let mut message =
        AssistantMessage::pending(api.clone(), provider.clone(), model, JsNumber::new(0.0));
    message.usage = Usage::zero();
    message
}

/// One message's text, for a request record.
fn message_text(message: &dpi_ai_core::Message) -> String {
    match message {
        dpi_ai_core::Message::User(user) => match &user.content {
            dpi_ai_core::message::UserContent::Text(text) => text.clone(),
            dpi_ai_core::message::UserContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(|block| match block {
                    dpi_ai_core::content::UserContentBlock::Text(text) => Some(text.text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("|"),
        },
        dpi_ai_core::Message::Assistant(assistant) => assistant
            .content
            .iter()
            .filter_map(|block| match block {
                dpi_ai_core::content::AssistantContent::Text(text) => Some(text.text.as_str()),
                dpi_ai_core::content::AssistantContent::ToolCall(call) => Some(call.name.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("|"),
        dpi_ai_core::Message::ToolResult(result) => result
            .content
            .iter()
            .filter_map(|block| match block {
                dpi_ai_core::content::UserContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("|"),
        dpi_ai_core::Message::System(system) => match &system.content {
            SystemContent::Text(text) => text.clone(),
            SystemContent::Blocks(blocks) => blocks
                .iter()
                .map(|block| block.text.as_str())
                .collect::<Vec<_>>()
                .join("|"),
        },
    }
}

/// A transcript store in memory: a flat branch, appends that return ids, and a projection that maps every
/// message entry one-to-one.
#[derive(Default)]
pub struct MemoryStore {
    entries: Mutex<Vec<SessionEntry>>,
    next: AtomicUsize,
}

impl MemoryStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// An id for the next entry.
    fn alloc(&self, prefix: &str) -> String {
        format!("{prefix}-{}", self.next.fetch_add(1, Ordering::SeqCst))
    }

    /// The entries appended so far.
    #[must_use]
    pub fn recorded(&self) -> Vec<SessionEntry> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn push(&self, entry: SessionEntry) -> String {
        let id = entry.id().to_owned();
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(entry);
        id
    }
}

impl SessionStore for MemoryStore {
    fn session_id(&self) -> String {
        "memory-session".to_owned()
    }

    fn session_file(&self) -> Option<String> {
        None
    }

    fn session_name(&self) -> Option<String> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .rev()
            .find_map(|entry| match entry {
                SessionEntry::Other { id, kind } if kind == "session_info" => Some(id.clone()),
                _ => None,
            })
    }

    fn cwd(&self) -> String {
        "/tmp/dpi-session-test".to_owned()
    }

    fn branch(&self) -> Vec<SessionEntry> {
        self.recorded()
    }

    fn branch_entries(&self) -> Vec<dpi_coding_agent::session_manager::SessionEntry> {
        // The double stores the session's view, so the store's shape is reconstructed from it, with a
        // parent chain from the order. What the view does not carry - a boundary's retained range and
        // file details, a custom message's body - is absent here; a test that needs those drives a
        // real `SessionManager`.
        let mut parent: Option<String> = None;
        let mut entries = Vec::new();
        for entry in self.recorded() {
            entries.push(file_entry(&entry, parent.as_deref()));
            parent = Some(entry.id().to_owned());
        }
        entries
    }

    fn entries(&self) -> Vec<SessionEntry> {
        self.recorded()
    }

    fn entry(&self, id: &str) -> Option<SessionEntry> {
        self.recorded().into_iter().find(|entry| entry.id() == id)
    }

    fn leaf_id(&self) -> Option<String> {
        self.recorded().last().map(|entry| entry.id().to_owned())
    }

    fn projection(&self) -> SessionProjection {
        let entries = self.recorded();
        let mut projection = SessionProjection::default();
        for entry in entries {
            let messages = match &entry {
                SessionEntry::Message { message, .. } => {
                    if message.role() == "assistant"
                        || message.role() == "user"
                        || message.role() == "system"
                        || message.role() == "toolResult"
                    {
                        vec![message.clone()]
                    } else {
                        Vec::new()
                    }
                }
                // A boundary contributes its summary, which is what the real store's projection does
                // and what makes a message after a compaction continue from a runnable context.
                SessionEntry::Compaction {
                    summary,
                    timestamp_ms,
                    ..
                } => vec![
                    dpi_coding_agent::messages::CompactionSummaryMessage {
                        summary: summary.clone(),
                        tokens_before: 0,
                        timestamp: JsNumber::new(*timestamp_ms),
                    }
                    .to_agent_message(),
                ],
                SessionEntry::BranchSummary { summary, .. } => vec![
                    dpi_coding_agent::messages::BranchSummaryMessage {
                        summary: summary.clone(),
                        from_id: None,
                        timestamp: JsNumber::new(0.0),
                    }
                    .to_agent_message(),
                ],
                _ => Vec::new(),
            };
            if messages.is_empty() {
                continue;
            }
            projection.messages.extend(messages.iter().cloned());
            projection.entries.push(
                dpi_coding_agent::core::agent_session::seams::ProjectedEntry {
                    source_entry_id: entry.id().to_owned(),
                    messages,
                },
            );
        }
        projection
    }

    fn append_message(&self, message: AgentMessage) -> String {
        let id = self.alloc("message");
        self.push(SessionEntry::Message { id, message })
    }

    fn append_custom_message(
        &self,
        custom_type: &str,
        _content: MessageContent,
        _display: bool,
        _details: Option<JsonValue>,
    ) -> String {
        let id = self.alloc("custom");
        self.push(SessionEntry::Other {
            id,
            kind: format!("custom_message:{custom_type}"),
        })
    }

    fn append_custom_entry(&self, custom_type: &str, _data: Option<JsonValue>) -> String {
        let id = self.alloc("custom-entry");
        self.push(SessionEntry::Other {
            id,
            kind: format!("custom:{custom_type}"),
        })
    }

    fn append_context_edit(&self, target_id: &str, replacement: Option<JsonValue>) -> String {
        let id = self.alloc("edit");
        self.push(SessionEntry::ContextEdit {
            id,
            target_id: target_id.to_owned(),
            replacement,
        })
    }

    fn append_compaction(
        &self,
        summary: &str,
        _first_kept_entry_id: &str,
        _tokens_before: f64,
        _details: Option<JsonValue>,
        _from_extension: bool,
        _usage: Option<Usage>,
    ) -> String {
        let id = self.alloc("compaction");
        self.push(SessionEntry::Compaction {
            id,
            timestamp_ms: 0.0,
            summary: summary.to_owned(),
            tokens_before: _tokens_before as i64,
            usage: None,
        })
    }

    fn append_model_change(&self, provider: &str, model_id: &str) -> String {
        let id = self.alloc("model");
        self.push(SessionEntry::ModelChange {
            id,
            provider: provider.to_owned(),
            model_id: model_id.to_owned(),
        })
    }

    fn append_thinking_level_change(&self, level: ModelThinkingLevel) -> String {
        let id = self.alloc("level");
        self.push(SessionEntry::ThinkingLevelChange { id, level })
    }

    fn append_session_info(&self, name: &str) -> String {
        let id = self.alloc("info");
        self.push(SessionEntry::Other {
            id: id.clone(),
            kind: "session_info".to_owned(),
        });
        // The name travels in the kind's payload in the real store; the double records it by keeping the
        // entry, which is what a `session_name` read walks.
        let _ = name;
        id
    }

    fn append_label_change(&self, entry_id: &str, _label: &str) -> String {
        let id = self.alloc("label");
        self.push(SessionEntry::Other {
            id,
            kind: format!("label:{entry_id}"),
        })
    }

    fn branch_with_summary(
        &self,
        _new_leaf: Option<&str>,
        summary: &str,
        _details: Option<JsonValue>,
        _from_extension: bool,
        _usage: Option<Usage>,
    ) -> String {
        let id = self.alloc("branch-summary");
        self.push(SessionEntry::BranchSummary {
            id,
            summary: summary.to_owned(),
            timestamp_ms: 0.0,
            usage: None,
        })
    }

    fn branch_to(&self, _entry_id: &str) {}

    fn reset_leaf(&self) {}

    fn fork_for_preview(&self) -> Option<Box<dyn SessionStore>> {
        // A fork the session may mutate without touching this store, which is what a boundary preview
        // needs. The entries are copied; the fork's appends are discarded with it.
        let fork = MemoryStore::new();
        {
            let mut entries = fork
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *entries = self.recorded();
        }
        fork.next
            .store(self.next.load(Ordering::SeqCst), Ordering::SeqCst);
        Some(Box::new(MemoryStore {
            entries: Mutex::new(self.recorded()),
            next: AtomicUsize::new(self.next.load(Ordering::SeqCst)),
        }))
    }
}

/// One entry of the double's view as the store's own shape, with `parent` as its parent.
fn file_entry(
    entry: &SessionEntry,
    parent: Option<&str>,
) -> dpi_coding_agent::session_manager::SessionEntry {
    use dpi_coding_agent::session_manager::SessionEntry as File;
    let id = entry.id().to_owned();
    let parent_id = parent.map(str::to_owned);
    let timestamp = String::new();
    let json = |value: &serde_json::Value| {
        dpi_ai_core::JsonValue::parse(&value.to_string()).unwrap_or(dpi_ai_core::JsonValue::Null)
    };
    match entry {
        SessionEntry::Message { message, .. } => File::Message {
            id,
            parent_id,
            timestamp,
            message: json(&serde_json::to_value(message).unwrap_or_default()),
        },
        SessionEntry::Compaction { summary, usage, .. } => File::Compaction {
            id,
            parent_id: parent_id.clone(),
            timestamp,
            summary: summary.clone(),
            first_kept_entry_id: parent_id.unwrap_or_default(),
            first_kept_entry_index: None,
            tokens_before: 0.0,
            details: None,
            usage: usage
                .as_ref()
                .map(|usage| json(&serde_json::to_value(usage).unwrap_or_default())),
            from_hook: None,
            system_message: None,
        },
        SessionEntry::BranchSummary { summary, usage, .. } => File::BranchSummary {
            id,
            parent_id,
            timestamp,
            from_id: String::new(),
            summary: summary.clone(),
            details: None,
            usage: usage
                .as_ref()
                .map(|usage| json(&serde_json::to_value(usage).unwrap_or_default())),
            from_hook: None,
        },
        SessionEntry::ThinkingLevelChange { level, .. } => File::ThinkingLevelChange {
            id,
            parent_id,
            timestamp,
            thinking_level: dpi_ai::models::thinking_level_name(*level).to_owned(),
        },
        SessionEntry::ModelChange {
            provider, model_id, ..
        } => File::ModelChange {
            id,
            parent_id,
            timestamp,
            provider: provider.clone(),
            model_id: model_id.clone(),
        },
        SessionEntry::ContextEdit {
            target_id,
            replacement,
            ..
        } => File::ContextEdit {
            id,
            parent_id,
            timestamp,
            target_id: target_id.clone(),
            replacement: replacement.clone(),
        },
        SessionEntry::Usage {
            provider,
            model,
            usage,
            ..
        } => File::Usage {
            id,
            parent_id,
            timestamp,
            kind: "usage".to_owned(),
            provider: provider.clone(),
            model: model.clone(),
            usage: json(&serde_json::to_value(usage).unwrap_or_default()),
            note: None,
        },
        // The view flattens every other kind to its name, so the double reports it as an extension
        // entry, which contributes no conversation - the same contribution the real entry has.
        SessionEntry::Other { kind, .. } => File::Custom {
            id,
            parent_id,
            timestamp,
            custom_type: kind.clone(),
            data: None,
        },
    }
}

/// Settings with every policy explicit, so a test never depends on a default it did not choose.
pub struct MemorySettings {
    compaction: Mutex<CompactionSettings>,
    retry: Mutex<RetrySettings>,
    steering: Mutex<dpi_agent::QueueMode>,
    follow_up: Mutex<dpi_agent::QueueMode>,
    thinking: Mutex<Option<ModelThinkingLevel>>,
    default_model: Mutex<Option<(String, String)>>,
    tools: Mutex<Option<Vec<String>>>,
    image_auto_resize: Mutex<bool>,
}

impl Default for MemorySettings {
    fn default() -> Self {
        Self {
            compaction: Mutex::new(CompactionSettings {
                enabled: false,
                reserve_tokens: 8000.0,
                keep_recent_tokens: 2000.0,
            }),
            retry: Mutex::new(RetrySettings {
                enabled: false,
                max_retries: 3,
                base_delay_ms: 1000.0,
                max_agent_delay_ms: 60_000.0,
            }),
            steering: Mutex::new(dpi_agent::QueueMode::OneAtATime),
            follow_up: Mutex::new(dpi_agent::QueueMode::OneAtATime),
            thinking: Mutex::new(Some(ModelThinkingLevel::Off)),
            default_model: Mutex::new(None),
            tools: Mutex::new(None),
            image_auto_resize: Mutex::new(false),
        }
    }
}

impl MemorySettings {
    /// Settings with auto-retry enabled at a zero delay, so a retry test does not sleep.
    #[must_use]
    pub fn retrying(max_retries: u32) -> Arc<Self> {
        let settings = Self::default();
        *settings
            .retry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = RetrySettings {
            enabled: true,
            max_retries,
            base_delay_ms: 0.0,
            max_agent_delay_ms: 0.0,
        };
        Arc::new(settings)
    }

    /// Settings with compaction enabled at `reserve`, for a threshold test.
    #[must_use]
    pub fn compacting(reserve_tokens: f64) -> Arc<Self> {
        let settings = Self::default();
        *settings
            .compaction
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = CompactionSettings {
            enabled: true,
            reserve_tokens,
            keep_recent_tokens: 100.0,
        };
        Arc::new(settings)
    }

    /// Sets the retry policy, for a test that needs a retried summarization.
    pub fn set_retry(&self, retry: RetrySettings) {
        *self
            .retry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = retry;
    }

    /// Sets `images.autoResize`, for a test that needs a prompt image resized.
    pub fn set_image_auto_resize(&self, value: bool) {
        *self
            .image_auto_resize
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = value;
    }

    /// The settings as the shared trait object a session takes.
    #[must_use]
    pub fn shared(self) -> Arc<dyn SettingsStore> {
        Arc::new(self)
    }
}

impl SettingsStore for MemorySettings {
    fn is_project_trusted(&self) -> bool {
        true
    }

    fn image_auto_resize(&self) -> bool {
        *self
            .image_auto_resize
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn shell_command_prefix(&self) -> String {
        String::new()
    }

    fn shell_path(&self) -> Option<String> {
        None
    }

    fn compaction_settings(&self, _model: Option<&Model>) -> CompactionSettings {
        *self
            .compaction
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn branch_summary_settings(
        &self,
    ) -> dpi_coding_agent::core::agent_session::seams::BranchSummarySettings {
        dpi_coding_agent::core::agent_session::seams::BranchSummarySettings {
            reserve_tokens: 1000.0,
            skip_prompt: false,
        }
    }

    fn retry_settings(&self) -> RetrySettings {
        *self
            .retry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn compaction_enabled(&self) -> bool {
        self.compaction_settings(None).enabled
    }

    fn set_compaction_enabled(&self, enabled: bool) -> bool {
        self.compaction
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .enabled = enabled;
        true
    }

    fn retry_enabled(&self) -> bool {
        self.retry_settings().enabled
    }

    fn set_retry_enabled(&self, enabled: bool) -> bool {
        self.retry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .enabled = enabled;
        true
    }

    fn steering_mode(&self) -> dpi_agent::QueueMode {
        *self
            .steering
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn set_steering_mode(&self, mode: dpi_agent::QueueMode) -> bool {
        *self
            .steering
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = mode;
        true
    }

    fn follow_up_mode(&self) -> dpi_agent::QueueMode {
        *self
            .follow_up
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn set_follow_up_mode(&self, mode: dpi_agent::QueueMode) -> bool {
        *self
            .follow_up
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = mode;
        true
    }

    fn model_thinking_level(&self, _provider: &str, _model_id: &str) -> Option<ModelThinkingLevel> {
        None
    }

    fn default_thinking_level(&self) -> Option<ModelThinkingLevel> {
        *self
            .thinking
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn set_default_thinking_level(&self, level: ModelThinkingLevel) -> bool {
        *self
            .thinking
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(level);
        true
    }

    fn set_default_model_and_provider(&self, provider: &str, model_id: &str) -> bool {
        *self
            .default_model
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((provider.to_owned(), model_id.to_owned()));
        true
    }

    fn enabled_models(&self) -> Option<Vec<String>> {
        None
    }

    fn set_enabled_models(&self, _patterns: Vec<String>) -> bool {
        true
    }

    fn default_tools(&self) -> Option<Vec<String>> {
        self.tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn theme(&self) -> Option<String> {
        None
    }

    fn reload(&self) -> Result<(), String> {
        Ok(())
    }
}

/// A model catalogue over one model, with auth always available.
pub struct MemoryModels {
    model: Model,
    virtual_models: Vec<Model>,
}

impl MemoryModels {
    /// A catalogue with one physical model.
    #[must_use]
    pub fn new(model: Model) -> Arc<Self> {
        Arc::new(Self {
            model,
            virtual_models: Vec::new(),
        })
    }

    /// A catalogue that also lists `model` as a virtual entry.
    #[must_use]
    pub fn with_virtual(mut self, model: Model) -> Self {
        self.virtual_models.push(model);
        self
    }
}

#[async_trait]
impl ModelCatalog for MemoryModels {
    fn get_model(&self, provider: &str, model_id: &str) -> Option<Model> {
        if self.model.provider.as_str() == provider && self.model.id == model_id {
            return Some(self.model.clone());
        }
        self.virtual_models
            .iter()
            .find(|model| model.provider.as_str() == provider && model.id == model_id)
            .cloned()
    }

    fn get_physical_model(&self, provider: &str, model_id: &str) -> Option<Model> {
        (self.model.provider.as_str() == provider && self.model.id == model_id)
            .then(|| self.model.clone())
    }

    fn available_models(&self) -> Vec<Model> {
        vec![self.model.clone()]
    }

    fn has_configured_auth(&self, _provider: &str) -> bool {
        true
    }

    fn is_using_oauth(&self, _provider: &str) -> bool {
        false
    }

    async fn auth(&self, _model: &Model) -> Result<ResolvedAuth, String> {
        Ok(ResolvedAuth {
            api_key: Some("test-key".to_owned()),
            headers: None,
            base_url: None,
            env: None,
        })
    }

    async fn check_auth(&self, _provider: &str) -> bool {
        true
    }

    async fn resolve_model(
        &self,
        request: ModelRouteRequest,
        _signal: &CancelToken,
    ) -> Result<ModelRoute, String> {
        Ok(ModelRoute {
            model: request.model,
            thinking_level: request.thinking_level,
            state: None,
        })
    }

    fn is_virtual(&self, model: &Model) -> bool {
        self.virtual_models.iter().any(|virtual_model| {
            virtual_model.provider == model.provider && virtual_model.id == model.id
        })
    }
}

/// A resource provider with no skills, prompts or context files.
#[derive(Default)]
pub struct EmptyResources {
    skills: Vec<Skill>,
    prompt: Option<String>,
}

impl EmptyResources {
    /// Resources with nothing configured.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Resources with one skill, whose body is `body` and whose file is at `path`.
    #[must_use]
    pub fn with_skill(_path: &str, name: &str, body: &str) -> Arc<Self> {
        let dir = std::env::temp_dir().join(format!("dpi-skill-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a temp directory");
        let file = dir.join(format!("{name}.md"));
        std::fs::write(&file, body).expect("the skill file");
        Arc::new(Self {
            skills: vec![Skill {
                name: name.to_owned(),
                description: format!("{name} skill"),
                file_path: file.to_string_lossy().into_owned(),
                base_dir: dir.to_string_lossy().into_owned(),
                source_info: None,
            }],
            prompt: None,
        })
    }
}

impl ResourceProvider for EmptyResources {
    fn system_prompt(&self) -> Option<String> {
        self.prompt.clone()
    }

    fn append_system_prompt(&self) -> Vec<String> {
        Vec::new()
    }

    fn skills(&self) -> Vec<Skill> {
        self.skills.clone()
    }

    fn context_files(&self) -> Vec<ContextFile> {
        Vec::new()
    }

    fn prompt_templates(
        &self,
    ) -> Vec<dpi_coding_agent::core::agent_session::seams::PromptTemplate> {
        Vec::new()
    }

    fn reload(&self) {}
}

/// A compactor whose preparation is decided by the test and whose summary is canned.
pub struct ScriptedCompactor {
    preparation: Mutex<Option<CompactionPreparation>>,
    summary: String,
    aborted: bool,
}

impl ScriptedCompactor {
    /// A compactor that summarizes with `summary` when `preparation` says there is something to compact.
    #[must_use]
    pub fn new(summary: &str) -> Arc<Self> {
        Arc::new(Self {
            preparation: Mutex::new(None),
            summary: summary.to_owned(),
            aborted: false,
        })
    }

    /// A compactor that reports a cancellation instead of summarizing.
    #[must_use]
    pub fn aborting() -> Arc<Self> {
        Arc::new(Self {
            preparation: Mutex::new(None),
            summary: String::new(),
            aborted: true,
        })
    }

    /// Sets what a preparation reports, for a test that wants compaction to be possible.
    pub fn set_preparation(&self, preparation: CompactionPreparation) {
        *self
            .preparation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(preparation);
    }
}

#[async_trait]
impl Compactor for ScriptedCompactor {
    fn prepare(&self, settings: CompactionSettings) -> Option<CompactionPreparation> {
        let _ = settings;
        self.preparation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    async fn summarize(
        &self,
        _preparation: &CompactionPreparation,
        _auth: &SummarizationAuth,
        _custom_instructions: Option<&str>,
        _callbacks: Option<&dyn dpi_ai::RetryCallbacks>,
        _signal: &CancelToken,
    ) -> Result<CompactionSummary, CompactionFailure> {
        if self.aborted {
            return Err(CompactionFailure::aborted());
        }
        Ok(CompactionSummary {
            summary: self.summary.clone(),
            usage: None,
            details: None,
        })
    }
}

/// A summarizer that answers with a canned branch summary.
pub struct CannedSummarizer;

#[async_trait]
impl BranchSummarizer for CannedSummarizer {
    async fn summarize(
        &self,
        entries: &[SessionEntry],
        _auth: &SummarizationAuth,
        _custom_instructions: Option<&str>,
        _replace: bool,
        _callbacks: Option<&dyn dpi_ai::RetryCallbacks>,
        _signal: &CancelToken,
    ) -> Result<BranchSummary, CompactionFailure> {
        Ok(BranchSummary {
            summary: format!("summarized {} entries", entries.len()),
            usage: None,
            read_files: Vec::new(),
            modified_files: Vec::new(),
        })
    }
}

/// An extension runtime the test scripts: an event set that has handlers for the tags it is told about, and
/// a reply per tag.
#[derive(Default)]
pub struct ScriptedExtensions {
    handled: Vec<String>,
    replies: Mutex<Vec<(String, ExtensionReply)>>,
    boundary: Mutex<Option<BoundaryResult>>,
    before_compact: Mutex<Option<BeforeCompactResult>>,
    before_agent_start: Mutex<Option<BeforeAgentStartResult>>,
    input: Mutex<Option<InputDecision>>,
    message_end: Mutex<Option<AgentMessage>>,
    tool_result: Mutex<Option<dpi_coding_agent::extensions::ToolResultEdit>>,
    events: Mutex<Vec<String>>,
    errors: Mutex<Vec<ExtensionError>>,
}

impl ScriptedExtensions {
    /// A runtime with no handlers at all.
    #[must_use]
    pub fn none() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// A runtime that handles `tags`, recording every event it is sent.
    #[must_use]
    pub fn handling(tags: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            handled: tags.iter().map(|tag| (*tag).to_owned()).collect(),
            ..Self::default()
        })
    }

    /// The event tags this runtime was sent, in order.
    #[must_use]
    pub fn events(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The handler failures reported.
    #[must_use]
    pub fn errors(&self) -> Vec<ExtensionError> {
        self.errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Answers a boundary dispatch with `result`.
    pub fn set_boundary(&self, result: BoundaryResult) {
        *self
            .boundary
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
    }

    /// Answers `session_before_compact` with `result`.
    pub fn set_before_compact(&self, result: BeforeCompactResult) {
        *self
            .before_compact
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
    }

    /// Answers `before_agent_start` with `result`.
    pub fn set_before_agent_start(&self, result: BeforeAgentStartResult) {
        *self
            .before_agent_start
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
    }

    /// Adds `reply` as the answer to every dispatch of `tag`.
    ///
    /// A tag with several replies answers all of them, in the order they were added, which is what
    /// the host's `last_reply` reads; a tag with none observes the event and changes nothing.
    pub fn reply(&self, tag: &str, reply: ExtensionReply) {
        self.replies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((tag.to_owned(), reply));
    }

    /// Answers `input` with `decision`.
    pub fn set_input(&self, decision: InputDecision) {
        *self
            .input
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(decision);
    }

    /// Replaces the finalized message.
    pub fn set_message_end(&self, message: AgentMessage) {
        *self
            .message_end
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(message);
    }
}

#[async_trait]
impl ExtensionRuntime for ScriptedExtensions {
    async fn emit(
        &self,
        event: &ExtensionEvent,
        _host: &dyn ExtensionHost,
    ) -> Result<Vec<ExtensionReply>, Vec<ExtensionError>> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(event.tag().to_owned());
        let replies = self
            .replies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(replies
            .iter()
            .filter(|(tag, _)| tag == event.tag())
            .map(|(_, reply)| reply.clone())
            .collect())
    }

    fn has_handlers(&self, tag: &str) -> bool {
        self.handled.iter().any(|handled| handled == tag)
    }

    async fn emit_tool_result(
        &self,
        event: &dpi_coding_agent::extensions::ToolResultFields<'_>,
        _host: &dyn ExtensionHost,
    ) -> Option<dpi_coding_agent::extensions::ToolResultEdit> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(format!("tool_result:{}", event.tool_name));
        self.tool_result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    async fn emit_boundary(
        &self,
        event: &ExtensionEvent,
        _host: &dyn ExtensionHost,
        preview: BoundaryPreviewFn<'_>,
    ) -> BoundaryResult {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(format!("boundary:{}", event.tag()));
        let result = self
            .boundary
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_default();
        // The session's preview must be callable, and the handler's own view of it is what decides
        // `continue`. Recording that it was called is enough here; the session's tests assert the content.
        let _ = preview(&result.entries);
        result
    }

    async fn emit_message_end(
        &self,
        _message: &AgentMessage,
        _host: &dyn ExtensionHost,
    ) -> Option<AgentMessage> {
        self.message_end
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    async fn emit_before_agent_start(
        &self,
        _trigger: &dpi_coding_agent::core::agent_session::config::RunTrigger,
        options: &PromptOptionsState,
        _host: &dyn ExtensionHost,
    ) -> BeforeAgentStartResult {
        self.before_agent_start
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_else(|| BeforeAgentStartResult {
                message: None,
                system_prompt: None,
                system_prompt_options: options.clone(),
            })
    }

    async fn emit_input(
        &self,
        _text: &str,
        _images: &[dpi_ai_core::ImageContent],
        _source: &str,
        _behavior: Option<&str>,
        _host: &dyn ExtensionHost,
    ) -> InputDecision {
        self.input
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or(InputDecision::Continue)
    }

    async fn emit_before_compact(
        &self,
        _preparation: &CompactionPreparation,
        _branch: &[SessionEntry],
        _custom_instructions: Option<&str>,
        _reason: &str,
        _will_retry: bool,
        _host: &dyn ExtensionHost,
    ) -> BeforeCompactResult {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push("session_before_compact".to_owned());
        self.before_compact
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_default()
    }

    async fn emit_before_tree(
        &self,
        _target_id: &str,
        _old_leaf_id: Option<&str>,
        _common_ancestor_id: Option<&str>,
        _entries: &[SessionEntry],
        _user_wants_summary: bool,
        _host: &dyn ExtensionHost,
    ) -> BeforeTreeResult {
        BeforeTreeResult::default()
    }

    async fn emit_resources_discover(
        &self,
        _cwd: &str,
        _reason: &str,
        _host: &dyn ExtensionHost,
    ) -> ResourcePaths {
        ResourcePaths::default()
    }

    fn command(&self, name: &str) -> Option<RegisteredCommand> {
        if name != "known" {
            return None;
        }
        Some(RegisteredCommand {
            name: "known".to_owned(),
            description: "a scripted command".to_owned(),
            source: "test".to_owned(),
            source_info: dpi_coding_agent::core::source_info::create_synthetic_source_info(
                "<extension:known>",
                &dpi_coding_agent::core::source_info::SyntheticSourceInfoOptions::new("test"),
            ),
            handler: Arc::new(|_args, _host| Box::pin(async { Ok(()) })),
            argument_completions: None,
        })
    }

    fn commands(&self) -> Vec<RegisteredCommand> {
        self.command("known").into_iter().collect()
    }

    fn registered_tools(&self) -> Vec<ToolDefinition> {
        Vec::new()
    }

    fn flag_values(&self) -> Vec<(String, JsonValue)> {
        Vec::new()
    }

    fn report_error(&self, error: ExtensionError) {
        self.errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(error);
    }

    fn invalidate(&self, _reason: &str) {}

    fn report_unhandled_mcp_servers(&self) {}

    fn mode(&self) -> ExtensionMode {
        ExtensionMode::Print
    }
}

/// A prompt builder that renders the custom prompt and appends one section, so a prompt diff is non-empty
/// when the loadout changes.
pub struct TestPrompt;

impl dpi_coding_agent::core::agent_session::config::SystemPromptBuilder for TestPrompt {
    fn sections(
        &self,
        options: &PromptOptionsState,
        _resources: &ResourceSnapshot,
    ) -> Vec<(String, String)> {
        vec![(
            "tools".to_owned(),
            format!("tools: {}", options.selected_tools.join(",")),
        )]
    }

    fn render(&self, options: &PromptOptionsState, _resources: &ResourceSnapshot) -> String {
        format!("prompt; tools: {}", options.selected_tools.join(","))
    }
}

/// A tool that echoes its `text` argument, so a tool-call turn has something observable.
pub struct EchoTool {
    name: String,
}

impl EchoTool {
    /// The tool, named `name`.
    #[must_use]
    pub fn new(name: &str) -> Arc<Self> {
        Arc::new(Self {
            name: name.to_owned(),
        })
    }

    /// Its definition, `direct` and active by default.
    #[must_use]
    pub fn definition(name: &str) -> ToolDefinition {
        ToolDefinition::direct(Self::new(name))
    }
}

#[async_trait]
impl AgentTool for EchoTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "echoes its input"
    }

    fn parameters(&self) -> &JsonObject {
        static PARAMETERS: std::sync::OnceLock<JsonObject> = std::sync::OnceLock::new();
        PARAMETERS.get_or_init(|| {
            let mut properties = JsonObject::new();
            let mut text = JsonObject::new();
            text.insert("type", "string");
            properties.insert("text", JsonValue::Object(text));
            let mut schema = JsonObject::new();
            schema.insert("type", "object");
            schema.insert("properties", JsonValue::Object(properties));
            schema
        })
    }

    async fn execute(
        &self,
        execution: dpi_agent::ToolExecution<'_>,
    ) -> Result<dpi_agent::AgentToolResult, dpi_agent::ToolFailure> {
        let text = execution
            .arguments
            .get("text")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        Ok(dpi_agent::AgentToolResult::text(format!("echo:{text}")))
    }
}

/// A physical model with a window and an output budget, on the scripted transport.
#[must_use]
pub fn model(context_window: f64, max_tokens: f64, reasoning: bool) -> Model {
    Model {
        model_type: None,
        id: "test-model".to_owned(),
        name: "test-model".to_owned(),
        api: Api::from("test"),
        provider: ProviderId::from("test"),
        base_url: "http://localhost:0".to_owned(),
        input: Vec::new(),
        input_limits: None,
        cost: dpi_ai_core::ModelCost::default(),
        headers: None,
        reasoning,
        thinking_level_map: None,
        prompt_cache: None,
        context_window: JsNumber::new(context_window),
        max_tokens: JsNumber::new(max_tokens),
        sampling_params: None,
        sampling_params_by_thinking_level: None,
        compat: None,
        extra: Extra::new(),
    }
}

/// A system message with `text`, for a store a test seeds.
#[must_use]
pub fn system_message(text: &str) -> AgentMessage {
    AgentMessage::system(SystemMessage {
        role: SystemRole::System,
        content: SystemContent::Text(text.to_owned()),
        sections: None,
        tools_added: None,
        tools_removed: None,
        timestamp: JsNumber::new(0.0),
        extra: Extra::new(),
    })
}

/// A compaction case's name, for an assertion message.
#[must_use]
pub fn case_name(case: CompactionCase) -> &'static str {
    match case {
        CompactionCase::None => "none",
        CompactionCase::OverflowNoRetry => "overflow-no-retry",
        CompactionCase::OverflowWithRetry { .. } => "overflow-with-retry",
        CompactionCase::Threshold => "threshold",
    }
}

/// A reason's name, for an assertion message.
#[must_use]
pub fn reason_name(reason: CompactionReason) -> &'static str {
    reason.as_str()
}
