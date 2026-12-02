// The event a Rust extension sees, and the result it may return.
//
// `core/extensions/types.ts` declares one `ExtensionEvent` union of 32 members, each a tagged object
// keyed by `type`. A JavaScript extension subscribes with `dpi.on("session_start", handler)`, which is
// an overloaded method per event name. Rust has no overload set, so the union is the seam: one
// [`ExtensionEvent`] enum whose tag is the original's `type`, and one
// [`Extension::on_event`](crate::extensions::Extension::on_event) that receives it.
//
// ## Why a tagged union rather than 32 methods
//
// The original's 32 `on` overloads exist because TypeScript infers the handler's argument from the
// literal. A Rust extension already knows its own types, so a single method taking the enum is both
// smaller and safer: a handler that receives one variant cannot be registered for another, and adding
// an event does not widen a trait with a new required method.
//
// ## What is not here
//
// The four UI events (`ui_prompt_start`, `ui_prompt_end`) and the context's `ui` member are the TUI
// surface. Extensions are written in Rust against this crate, so the UI half is not modelled: a
// Rust extension that wants to draw registers a render callback through the host instead. The
// render-facing members of `ToolDefinition` (`renderShell`, `renderCall`, `renderResult`) are
// likewise the TUI's, and are listed in the crate's `EXCLUDED` set with the rest of `dpi-tui`.

use dpi_ai_core::JsNumber;
use dpi_ai_core::JsonValue;
use serde::{Deserialize, Serialize};

/// Where the agent is running, mirroring `ExtensionMode`.
///
/// A Rust extension is one of these too: the same extension may be loaded into the interactive TUI,
/// the RPC server, or a print-mode run, and several events only make sense in one of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExtensionMode {
    /// The interactive terminal UI.
    Tui,
    /// The RPC server.
    Rpc,
    /// A JSON stdout run.
    Json,
    /// A one-shot print run.
    Print,
}

impl ExtensionMode {
    /// The mode's wire spelling, which is the original's union member.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ExtensionMode::Tui => "tui",
            ExtensionMode::Rpc => "rpc",
            ExtensionMode::Json => "json",
            ExtensionMode::Print => "print",
        }
    }

    /// Whether the mode can draw or ask a question, which the original calls `hasUI`.
    ///
    /// True for the TUI and the RPC server, because both can show a dialog. An extension that
    /// guards on this is guarding against a headless run, not against the TUI specifically.
    #[must_use]
    pub fn has_ui(self) -> bool {
        matches!(self, ExtensionMode::Tui | ExtensionMode::Rpc)
    }
}

/// Why a session start happened, mirroring the `reason` member.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionStartReason {
    /// The process started.
    Startup,
    /// The extensions were reloaded.
    Reload,
    /// A new session was opened.
    New,
    /// An existing session was resumed.
    Resume,
    /// A conversation was forked.
    Fork,
}

impl SessionStartReason {
    /// The wire spelling, which is the original's literal.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            SessionStartReason::Startup => "startup",
            SessionStartReason::Reload => "reload",
            SessionStartReason::New => "new",
            SessionStartReason::Resume => "resume",
            SessionStartReason::Fork => "fork",
        }
    }
}

/// A project-trust decision, mirroring `ProjectTrustEventDecision`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TrustDecision {
    /// Trust the project.
    Yes,
    /// Do not trust the project.
    No,
    /// Ask the user.
    Undecided,
}

/// What an extension is asked, or told, in each event.
///
/// One variant per member of the original's `ExtensionEvent` union, minus the two UI ones. The
/// payload is kept as named fields rather than a JSON blob wherever the original declares fields,
/// because a Rust extension implements behaviour against them; only the provider-request payloads,
/// whose shape belongs to `dpi-ai`, stay a [`JsonValue`].
#[allow(clippy::large_enum_variant)]
// The `ToolResult` variant is the largest because it mirrors the original's event object, which
// carries a content array, a details payload and a usage block. An event is built once, matched once
// and dropped, so boxing the one variant a handler may rewrite would cost an allocation on the path
// every tool call takes, to save bytes on a value that lives for one dispatch.
#[derive(Clone, Debug, PartialEq)]
pub enum ExtensionEvent {
    /// Ask whether the project in `cwd` is trusted. The only event whose result is a decision.
    ProjectTrust {
        /// The directory being trusted.
        cwd: String,
    },
    /// Offer additional resource paths after a session starts.
    ResourcesDiscover {
        /// The working directory.
        cwd: String,
        /// Why discovery is running.
        reason: DiscoverReason,
    },
    /// A session started, loaded or reloaded.
    SessionStart {
        /// Why.
        reason: SessionStartReason,
        /// The previously active session file, for `new`, `resume` and `fork`.
        previous_session_file: Option<String>,
    },
    /// The session's metadata changed.
    SessionInfoChanged {
        /// The current normalized session name, or `None` when it was cleared.
        name: Option<String>,
    },
    /// Before switching to another session. Cancellable.
    SessionBeforeSwitch {
        /// Whether the target is a new or a resumed session.
        reason: SessionSwitchReason,
        /// The session being switched to.
        target_session_file: Option<String>,
    },
    /// Before forking the conversation. Cancellable.
    SessionBeforeFork {
        /// The entry the fork starts from.
        entry_id: Option<String>,
    },
    /// Before compacting the conversation. Cancellable, and may replace the instructions.
    SessionBeforeCompact {
        /// How many tokens the history holds, and what would be compacted.
        tokens_before: JsNumber,
        /// What the compaction would do: the preparation a handler reads to decide what to keep.
        preparation: JsonValue,
        /// The branch entries it would summarize.
        branch_entries: Vec<JsonValue>,
        /// The instructions the compactor would use.
        custom_instructions: Option<String>,
        /// What triggered it: `manual`, `threshold` or `overflow`.
        reason: String,
        /// Whether the aborted turn is retried after this compaction.
        will_retry: bool,
    },
    /// A compaction finished.
    SessionCompact {
        /// The summary that replaced the history.
        summary: String,
        /// How many tokens the history held.
        tokens_before: JsNumber,
    },
    /// A compaction failed.
    SessionCompactFailed {
        /// The failure a user reads.
        message: String,
    },
    /// The process is shutting down.
    SessionShutdown {
        /// Whether the shutdown was requested by an extension.
        by_extension: bool,
    },
    /// An extension registered or unregistered an MCP server after binding.
    McpServersChange {
        /// Every registered server after the change, as the original's objects.
        servers: Vec<JsonValue>,
    },
    /// Before moving through conversation history. Cancellable.
    SessionBeforeTree {
        /// The entry being moved to.
        entry_id: Option<String>,
        /// The branch state before the move.
        preparation: JsonValue,
    },
    /// History navigation finished.
    SessionTree {
        /// The entry that is now current.
        entry_id: Option<String>,
    },
    /// The transcript is about to be turned into a request.
    ///
    /// It carries the conversation because a `context` handler's job is to prune or rewrite it, and dpi
    /// hands the handler the messages *without* the system prompt, re-attaching the prompt afterwards.
    /// A handler may answer with a replacement list or edit this one in place; both are the same edit,
    /// which is why the event owns the list rather than describing it.
    Context {
        /// The conversation, system prompt excluded.
        ///
        /// `AgentMessage`, not `dpi_ai_core::Message`: the transcript carries entries a provider would
        /// never see (a bash execution, a compaction summary, an injected message), and a handler that
        /// echoes the list back must not lose them.
        messages: Vec<dpi_agent::AgentMessage>,
    },
    /// The same, with the system prompt included in what the handler reads.
    ///
    /// Two variants rather than a `with_system` flag because the original declares two events with
    /// two tags, and a flag would make one variant answer to two tags - which is how a contract
    /// silently loses the distinction a host routes on.
    ContextWithSystem {
        /// The conversation, the system prompt included.
        ///
        /// `AgentMessage` for the same reason [`ExtensionEvent::Context`] uses it.
        messages: Vec<dpi_agent::AgentMessage>,
    },
    /// A cache-warming decision was made. Reaches the `cache_warming_decision` handler.
    CacheWarmingDecision {
        /// The decision, as the original's event object.
        decision: JsonValue,
    },
    /// Before a provider request is sent. The handler may replace the payload.
    BeforeProviderRequest {
        /// The request payload about to be sent.
        payload: JsonValue,
    },
    /// Before a provider request's headers are finalised.
    BeforeProviderHeaders {
        /// The headers about to be sent.
        headers: JsonValue,
    },
    /// After a provider responded, before the body is read.
    AfterProviderResponse {
        /// The response status and headers.
        response: JsonValue,
    },
    /// One raw provider stream event.
    ProviderStreamEvent {
        /// The event, as the provider emitted it.
        event: JsonValue,
    },
    /// Before the agent starts a turn.
    ///
    /// The handler reads `systemPrompt` and may mutate `systemPromptOptions`: dpi renders the prompt
    /// before dispatch and lets an earlier handler's change reach a later one, which is why the
    /// options are part of the event rather than only of the run.
    BeforeAgentStart {
        /// Which prompt kind started the turn.
        kind: AgentStartKind,
        /// The prompt as rendered from the options, including any earlier handler's override.
        system_prompt: String,
        /// The prompt sections, which a handler may rewrite in place.
        system_prompt_options: JsonValue,
        /// The raw user prompt, for a run started by one.
        prompt: Option<String>,
        /// Images attached to the user prompt.
        images: Vec<dpi_ai_core::ImageContent>,
        /// The custom message that started the run, when one did.
        message: Option<JsonValue>,
    },
    /// The agent started a turn.
    AgentStart,
    /// The agent finished a turn.
    AgentEnd {
        /// What the turn ended as.
        outcome: AgentActivityOutcome,
        /// The run's messages, which is what a handler reads `event.messages` for.
        ///
        /// dpi's `AgentEndEvent` carries them (`types.ts:995`), and an extension that inspects the
        /// transcript at the end of a run reads exactly this field - a goal tracker summing the tokens
        /// of an aborted assistant message among them.
        messages: Vec<dpi_agent::AgentMessage>,
    },
    /// Before the agent settles, which the handler may veto.
    AgentBeforeSettle,
    /// The agent settled.
    AgentSettled,
    /// A turn started.
    TurnStart,
    /// A turn ended, which the handler may veto.
    TurnEnd,
    /// An assistant message started streaming.
    MessageStart,
    /// An assistant message received a delta.
    MessageUpdate,
    /// An assistant message finished.
    ///
    /// It carries the message because a `message_end` handler's job is to rewrite it, and the handler
    /// is a JavaScript function reading `event.message`. The dedicated
    /// [`crate::core::agent_session::extensions::ExtensionRuntime::emit_message_end`] takes the message
    /// as a parameter for a *Rust* extension; the event object needs it for a scripted one, and both
    /// describe the same dispatch.
    MessageEnd {
        /// The message that finished.
        message: dpi_agent::AgentMessage,
    },
    /// A tool call started executing.
    ToolExecutionStart {
        /// The tool's name.
        tool_name: String,
        /// The call id, unique within the session.
        tool_call_id: String,
    },
    /// A tool call reported progress.
    ToolExecutionUpdate {
        /// The tool's name.
        tool_name: String,
        /// The call id.
        tool_call_id: String,
    },
    /// A tool call finished executing.
    ToolExecutionEnd {
        /// The tool's name.
        tool_name: String,
        /// The call id.
        tool_call_id: String,
        /// Whether the result is an error.
        is_error: bool,
    },
    /// The active model changed.
    ModelSelect {
        /// Where the change came from.
        source: ModelSelectSource,
    },
    /// The thinking level changed.
    ThinkingLevelSelect {
        /// The new level, as the original's spelling.
        level: String,
    },
    /// The user ran a `!` command.
    UserBash {
        /// The command line.
        command: String,
    },
    /// Input arrived from a user or an extension.
    Input {
        /// Where it came from.
        source: InputSource,
        /// The text.
        text: String,
        /// Attached images, if any.
        images: Vec<dpi_ai_core::ImageContent>,
        /// How it will be delivered while streaming, or absent when idle.
        streaming_behavior: Option<String>,
    },
    /// A tool is about to be called. The handler may block it.
    ToolCall {
        /// The tool's name, which decides the typed payload in the original.
        tool_name: String,
        /// The arguments, as they will be validated.
        input: JsonValue,
        /// The session's id for this call, the same one [`ExtensionEvent::ToolResult`] carries.
        ///
        /// It is the only key that ties a call to its result, which is what a handler needs to keep
        /// something per call: sudo's extension writes a temp password file here and deletes it when the
        /// result arrives. dpi sets it from `toolCall.id` in `_beforeToolCall`.
        tool_call_id: String,
    },
    /// A tool returned. The handler may replace the result.
    ///
    /// The members are the original's `ToolResultEvent`: a handler that redacts what a tool returned
    /// replaces `content`, and one that only reclassifies a failure replaces `is_error`. Carrying only
    /// a single `output` would make both impossible.
    ToolResult {
        /// The tool's name.
        tool_name: String,
        /// The call's id, `<parent id>/<n>` for a nested call.
        tool_call_id: String,
        /// Set when another tool issued this call, such as a codemode script.
        parent_tool_call_id: Option<String>,
        /// The arguments the call was made with.
        input: JsonValue,
        /// What the tool returned to the model.
        content: Vec<dpi_ai_core::content::UserContentBlock>,
        /// Machine-readable result for a tool that declares an `outputSchema`.
        ///
        /// A handler that redacts `content` should replace this too; the original drops it when
        /// `content` is replaced without it, because the two would no longer agree.
        structured_content: Option<JsonValue>,
        /// Whether the result is an error.
        is_error: bool,
        /// Usage from the tool execution itself, when it reported one.
        usage: Option<dpi_ai_core::Usage>,
        /// Tool-specific details for the UI. Not sent to the model.
        details: Option<JsonValue>,
    },
}

/// The members of a `tool_result` event, which a dispatcher needs together.
///
/// A struct rather than the variant itself so the dispatcher can hand one value through the handler
/// chain and rebuild the variant per handler with the running state, without copying the whole event
/// union - whose largest variant is a transcript - on every step.
#[derive(Clone, Debug)]
pub struct ToolResultFields<'a> {
    /// The tool's name.
    pub tool_name: &'a str,
    /// The call's id.
    pub tool_call_id: &'a str,
    /// Set when another tool issued this call.
    pub parent_tool_call_id: Option<&'a str>,
    /// The arguments the call was made with.
    pub input: &'a JsonValue,
    /// What the tool returned to the model.
    pub content: &'a [dpi_ai_core::content::UserContentBlock],
    /// Machine-readable result for a tool that declares an `outputSchema`.
    pub structured_content: Option<&'a JsonValue>,
    /// Whether the result is an error.
    pub is_error: bool,
    /// Usage from the tool execution.
    pub usage: Option<&'a dpi_ai_core::Usage>,
    /// Tool-specific details for the UI.
    pub details: Option<&'a JsonValue>,
}

impl ExtensionEvent {
    /// The event as the original's wire object: a `type` member plus that event's declared fields.
    ///
    /// Written out rather than derived, because the original's field names are camelCase and several
    /// variants carry a field the Rust variant does not (`agent_start` has no payload upstream, so a
    /// derive would invent one). Each arm follows the interface the original declares for it; a field
    /// the original omits when it is absent is omitted here too, since `undefined` and a missing key
    /// are the same thing to a handler reading it.
    ///
    /// A Rust extension never sees this: it matches on the enum. It exists for the JavaScript engine,
    /// where the handler receives exactly what dpi's handler receives.
    #[must_use]
    pub fn to_wire(&self) -> serde_json::Value {
        use serde_json::{Map, Value as Json};
        let mut object = Map::new();
        let mut field = |name: &str, value: Json| {
            object.insert(name.to_owned(), value);
        };
        match self {
            ExtensionEvent::ProjectTrust { cwd } => {
                field("cwd", Json::String(cwd.clone()));
            }
            ExtensionEvent::ResourcesDiscover { cwd, reason } => {
                field("cwd", Json::String(cwd.clone()));
                field("reason", Json::String(reason.as_str().to_owned()));
            }
            ExtensionEvent::SessionStart {
                reason,
                previous_session_file,
            } => {
                field("reason", Json::String(reason.as_str().to_owned()));
                if let Some(file) = previous_session_file {
                    field("previousSessionFile", Json::String(file.clone()));
                }
            }
            ExtensionEvent::SessionInfoChanged { name } => {
                if let Some(name) = name {
                    field("name", Json::String(name.clone()));
                }
            }
            ExtensionEvent::SessionBeforeSwitch {
                reason,
                target_session_file,
            } => {
                field("reason", Json::String(reason.as_str().to_owned()));
                if let Some(file) = target_session_file {
                    field("targetSessionFile", Json::String(file.clone()));
                }
            }
            ExtensionEvent::SessionBeforeFork { entry_id } => {
                if let Some(id) = entry_id {
                    field("entryId", Json::String(id.clone()));
                }
            }
            ExtensionEvent::SessionBeforeCompact {
                tokens_before,
                preparation,
                branch_entries,
                custom_instructions,
                reason,
                will_retry,
            } => {
                field("tokensBefore", Json::from(tokens_before.get()));
                field("preparation", Json::from(preparation.clone()));
                field(
                    "branchEntries",
                    serde_json::to_value(branch_entries).unwrap_or(Json::Null),
                );
                if let Some(instructions) = custom_instructions {
                    field("customInstructions", Json::String(instructions.clone()));
                }
                field("reason", Json::String(reason.clone()));
                field("willRetry", Json::Bool(*will_retry));
            }
            ExtensionEvent::SessionCompact {
                summary,
                tokens_before,
            } => {
                field("summary", Json::String(summary.clone()));
                field("tokensBefore", Json::from(tokens_before.get()));
            }
            ExtensionEvent::SessionCompactFailed { message } => {
                field("message", Json::String(message.clone()));
            }
            ExtensionEvent::SessionShutdown { by_extension } => {
                field("byExtension", Json::Bool(*by_extension));
            }
            ExtensionEvent::McpServersChange { servers } => {
                field(
                    "servers",
                    Json::Array(
                        servers
                            .iter()
                            .map(|server| Json::from(server.clone()))
                            .collect(),
                    ),
                );
            }
            ExtensionEvent::SessionBeforeTree {
                entry_id,
                preparation,
            } => {
                field("preparation", Json::from(preparation.clone()));
                if let Some(id) = entry_id {
                    field("entryId", Json::String(id.clone()));
                }
            }
            ExtensionEvent::SessionTree { entry_id } => {
                if let Some(id) = entry_id {
                    field("entryId", Json::String(id.clone()));
                }
            }
            ExtensionEvent::Context { messages }
            | ExtensionEvent::ContextWithSystem { messages } => {
                // The conversation is the event, so it is what a handler is given.
                field(
                    "messages",
                    serde_json::to_value(messages).unwrap_or(Json::Null),
                );
            }
            ExtensionEvent::CacheWarmingDecision { decision } => {
                // dpi's event declares `action`, not a `decision` object. Accept either shape from the
                // host so a caller passing the warmer's decision still reaches the handler.
                let decision = Json::from(decision.clone());
                let action = decision.get("action").cloned().unwrap_or(decision);
                field("action", action);
            }
            ExtensionEvent::BeforeProviderRequest { payload } => {
                field("payload", Json::from(payload.clone()));
            }
            ExtensionEvent::BeforeProviderHeaders { headers } => {
                field("headers", Json::from(headers.clone()));
            }
            ExtensionEvent::AfterProviderResponse { response } => {
                field("response", Json::from(response.clone()));
            }
            ExtensionEvent::ProviderStreamEvent { event } => {
                field("event", Json::from(event.clone()));
            }
            ExtensionEvent::BeforeAgentStart {
                kind,
                system_prompt,
                system_prompt_options,
                prompt,
                images,
                message,
            } => {
                field("kind", Json::String(kind.as_str().to_owned()));
                field("systemPrompt", Json::String(system_prompt.clone()));
                field(
                    "systemPromptOptions",
                    Json::from(system_prompt_options.clone()),
                );
                if let Some(prompt) = prompt {
                    field("prompt", Json::String(prompt.clone()));
                    field("messageType", Json::String("user".to_owned()));
                }
                if !images.is_empty() {
                    field("images", serde_json::to_value(images).unwrap_or(Json::Null));
                }
                if let Some(message) = message {
                    field("message", Json::from(message.clone()));
                    field("messageType", Json::String("custom".to_owned()));
                }
            }
            ExtensionEvent::AgentEnd { outcome, messages } => {
                field("outcome", Json::String(outcome.as_str().to_owned()));
                field(
                    "messages",
                    serde_json::to_value(messages).unwrap_or(Json::Null),
                );
            }
            // The events whose payload is the event itself, which is what a scripted handler reads.
            ExtensionEvent::AgentStart
            | ExtensionEvent::AgentBeforeSettle
            | ExtensionEvent::AgentSettled
            | ExtensionEvent::TurnStart
            | ExtensionEvent::TurnEnd
            | ExtensionEvent::MessageStart
            | ExtensionEvent::MessageUpdate => {}
            ExtensionEvent::MessageEnd { message } => {
                field(
                    "message",
                    serde_json::to_value(message).unwrap_or(Json::Null),
                );
            }
            ExtensionEvent::ToolExecutionStart {
                tool_name,
                tool_call_id,
            }
            | ExtensionEvent::ToolExecutionUpdate {
                tool_name,
                tool_call_id,
            } => {
                field("toolName", Json::String(tool_name.clone()));
                field("toolCallId", Json::String(tool_call_id.clone()));
            }
            ExtensionEvent::ToolExecutionEnd {
                tool_name,
                tool_call_id,
                is_error,
            } => {
                field("toolName", Json::String(tool_name.clone()));
                field("toolCallId", Json::String(tool_call_id.clone()));
                field("isError", Json::Bool(*is_error));
            }
            ExtensionEvent::ModelSelect { source } => {
                field("source", Json::String(source.as_str().to_owned()));
            }
            ExtensionEvent::ThinkingLevelSelect { level } => {
                field("level", Json::String(level.clone()));
            }
            ExtensionEvent::UserBash { command } => {
                field("command", Json::String(command.clone()));
            }
            ExtensionEvent::Input {
                text,
                images,
                source,
                streaming_behavior,
            } => {
                field("source", Json::String(source.as_str().to_owned()));
                field("text", Json::String(text.clone()));
                if !images.is_empty() {
                    field("images", serde_json::to_value(images).unwrap_or(Json::Null));
                }
                if let Some(behavior) = streaming_behavior {
                    field("streamingBehavior", Json::String(behavior.clone()));
                }
            }
            ExtensionEvent::ToolCall {
                tool_name,
                input,
                tool_call_id,
            } => {
                field("toolName", Json::String(tool_name.clone()));
                field("toolCallId", Json::String(tool_call_id.clone()));
                field("input", Json::from(input.clone()));
            }
            ExtensionEvent::ToolResult {
                tool_name,
                tool_call_id,
                parent_tool_call_id,
                input,
                content,
                structured_content,
                is_error,
                usage,
                details,
            } => {
                field("toolName", Json::String(tool_name.clone()));
                field("toolCallId", Json::String(tool_call_id.clone()));
                if let Some(parent) = parent_tool_call_id {
                    field("parentToolCallId", Json::String(parent.clone()));
                }
                field("input", Json::from(input.clone()));
                field(
                    "content",
                    serde_json::to_value(content).unwrap_or(Json::Null),
                );
                if let Some(structured) = structured_content {
                    field("structuredContent", Json::from(structured.clone()));
                }
                field("isError", Json::Bool(*is_error));
                if let Some(usage) = usage {
                    // `Usage` has no `serde_json` `From`, so it goes through its own `Serialize`.
                    field("usage", serde_json::to_value(usage).unwrap_or(Json::Null));
                }
                if let Some(details) = details {
                    field("details", Json::from(details.clone()));
                }
            }
        }
        object.insert("type".to_owned(), Json::String(self.tag().to_owned()));
        Json::Object(object)
    }
}

impl ExtensionEvent {
    /// The event's tag, which is the original's `type` member.
    ///
    /// One place decides the spelling, so a host that routes by tag and a handler that matches on the
    /// variant cannot disagree.
    #[must_use]
    pub fn tag(&self) -> &'static str {
        match self {
            ExtensionEvent::ProjectTrust { .. } => "project_trust",
            ExtensionEvent::ResourcesDiscover { .. } => "resources_discover",
            ExtensionEvent::SessionStart { .. } => "session_start",
            ExtensionEvent::SessionInfoChanged { .. } => "session_info_changed",
            ExtensionEvent::SessionBeforeSwitch { .. } => "session_before_switch",
            ExtensionEvent::SessionBeforeFork { .. } => "session_before_fork",
            ExtensionEvent::SessionBeforeCompact { .. } => "session_before_compact",
            ExtensionEvent::SessionCompact { .. } => "session_compact",
            ExtensionEvent::SessionCompactFailed { .. } => "session_compact_failed",
            ExtensionEvent::SessionShutdown { .. } => "session_shutdown",
            ExtensionEvent::McpServersChange { .. } => "mcp_servers_change",
            ExtensionEvent::SessionBeforeTree { .. } => "session_before_tree",
            ExtensionEvent::SessionTree { .. } => "session_tree",
            ExtensionEvent::Context { .. } => "context",
            ExtensionEvent::ContextWithSystem { .. } => "context_with_system",
            ExtensionEvent::CacheWarmingDecision { .. } => "cache_warming_decision",
            ExtensionEvent::BeforeProviderRequest { .. } => "before_provider_request",
            ExtensionEvent::BeforeProviderHeaders { .. } => "before_provider_headers",
            ExtensionEvent::AfterProviderResponse { .. } => "after_provider_response",
            ExtensionEvent::ProviderStreamEvent { .. } => "provider_stream_event",
            ExtensionEvent::BeforeAgentStart { .. } => "before_agent_start",
            ExtensionEvent::AgentStart => "agent_start",
            ExtensionEvent::AgentEnd { .. } => "agent_end",
            ExtensionEvent::AgentBeforeSettle => "agent_before_settle",
            ExtensionEvent::AgentSettled => "agent_settled",
            ExtensionEvent::TurnStart => "turn_start",
            ExtensionEvent::TurnEnd => "turn_end",
            ExtensionEvent::MessageStart => "message_start",
            ExtensionEvent::MessageUpdate => "message_update",
            ExtensionEvent::MessageEnd { .. } => "message_end",
            ExtensionEvent::ToolExecutionStart { .. } => "tool_execution_start",
            ExtensionEvent::ToolExecutionUpdate { .. } => "tool_execution_update",
            ExtensionEvent::ToolExecutionEnd { .. } => "tool_execution_end",
            ExtensionEvent::ModelSelect { .. } => "model_select",
            ExtensionEvent::ThinkingLevelSelect { .. } => "thinking_level_select",
            ExtensionEvent::UserBash { .. } => "user_bash",
            ExtensionEvent::Input { .. } => "input",
            ExtensionEvent::ToolCall { .. } => "tool_call",
            ExtensionEvent::ToolResult { .. } => "tool_result",
        }
    }
}

/// Why resource discovery is running, mirroring `ResourcesDiscoverEvent.reason`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiscoverReason {
    /// The process started.
    Startup,
    /// The extensions were reloaded.
    Reload,
}

impl DiscoverReason {
    /// The wire spelling, which is the original's literal.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            DiscoverReason::Startup => "startup",
            DiscoverReason::Reload => "reload",
        }
    }
}

/// Whether a session switch targets a new or a resumed session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionSwitchReason {
    /// A new session.
    New,
    /// A resumed session.
    Resume,
}

impl SessionSwitchReason {
    /// The wire spelling, which is the original's literal.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            SessionSwitchReason::New => "new",
            SessionSwitchReason::Resume => "resume",
        }
    }
}

/// Which prompt kind started a turn, mirroring `BeforeAgentStartEvent`'s two variants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentStartKind {
    /// A user prompt.
    User,
    /// A custom entry the agent was started from.
    Custom,
}

impl AgentStartKind {
    /// The wire spelling, which is the original's literal.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            AgentStartKind::User => "user",
            AgentStartKind::Custom => "custom",
        }
    }
}

/// How a turn ended, mirroring `AgentActivityOutcome`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentActivityOutcome {
    /// The turn completed.
    Completed,
    /// The turn was aborted.
    Aborted,
    /// The turn failed.
    Error,
}

impl AgentActivityOutcome {
    /// The wire spelling, which is the original's literal.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            AgentActivityOutcome::Completed => "completed",
            AgentActivityOutcome::Aborted => "aborted",
            AgentActivityOutcome::Error => "error",
        }
    }
}

/// Where a model change came from, mirroring `ModelSelectSource`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelSelectSource {
    /// Set explicitly, such as by a command.
    Set,
    /// Cycled to the next model.
    Cycle,
    /// Restored from the session's record.
    Restore,
}

impl ModelSelectSource {
    /// The wire spelling, which is the original's literal.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ModelSelectSource::Set => "set",
            ModelSelectSource::Cycle => "cycle",
            ModelSelectSource::Restore => "restore",
        }
    }
}

/// Who delivered input, mirroring `InputSource`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InputSource {
    /// The interactive UI.
    Interactive,
    /// The RPC server.
    Rpc,
    /// Another extension.
    Extension,
}

impl InputSource {
    /// The wire spelling, which is the original's literal.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            InputSource::Interactive => "interactive",
            InputSource::Rpc => "rpc",
            InputSource::Extension => "extension",
        }
    }
}
