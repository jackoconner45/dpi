// What an extension's handler returns, and how the host reads it.
//
// The original's `ExtensionHandler<E, R>` returns `Promise<R | void> | R | void`, and `R` differs per
// event: `ContextEventResult` may replace the transcript, `ToolCallEventResult` may block a call,
// `ProjectTrustEventResult` answers a question, and most events take no result at all. A Rust handler
// cannot return one type per event, so [`ExtensionReply`] is the union, and a variant the host did not
// ask for is ignored rather than refused: an extension that answers an event it never receives has
// made no claim about behaviour.
//
// ## Why the host ignores rather than rejects
//
// The original's `R` is a compile-time constraint per overload, so a wrong reply could not be written.
// Here it can, and the two defensible choices are to refuse the reply or to ignore it. Ignoring is
// right because a reply is an offer: a `Context` reply that replaces messages has no meaning on
// `agent_start`, and silently dropping it changes nothing an author could observe. Refusing would
// turn a harmless extra field into a session failure.

use dpi_ai_core::JsonValue;

use crate::extensions::TrustDecision;

/// The trust answer: a decision plus whether the user asked to remember it.
///
/// A struct rather than a bare decision because the original's `ProjectTrustEventResult` carries both
/// `trusted` and `remember`, and the second member is the one that persists the first across sessions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrustAnswer {
    /// The decision, where `Undecided` leaves the question open.
    pub trusted: TrustDecision,
    /// Whether the user asked to remember the decision.
    pub remember: bool,
}

#[allow(non_upper_case_globals)]
impl TrustAnswer {
    /// Trust the project.
    pub const Yes: Self = Self {
        trusted: TrustDecision::Yes,
        remember: false,
    };
    /// Do not trust the project.
    pub const No: Self = Self {
        trusted: TrustDecision::No,
        remember: false,
    };
    /// Leave the decision to the user.
    pub const Undecided: Self = Self {
        trusted: TrustDecision::Undecided,
        remember: false,
    };

    /// Whether the answer settles the question.
    #[must_use]
    pub fn is_decided(self) -> bool {
        self.trusted != TrustDecision::Undecided
    }

    /// The same decision, with `remember` set.
    #[must_use]
    pub fn with_remember(self, remember: bool) -> Self {
        Self { remember, ..self }
    }
}

/// Why a tool call was blocked, and whether the batch should stop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCallVeto {
    /// The reason a user reads, or `None` for a bare refusal.
    pub reason: Option<String>,
    /// Hint that the agent should stop after the current batch.
    ///
    /// The original only stops when *every* finalized result in the batch sets this, which the caller
    /// that owns the batch decides; one veto carrying the hint is not enough.
    pub end_turn: bool,
}

/// A partial replacement of a tool result. `ToolResultEventResult`.
///
/// Every member is optional because the original's is: a handler that redacts what a tool returned
/// replaces `content` only, one that reclassifies a failure replaces `is_error` only, and a handler
/// that answers with nothing changes nothing. A struct with one required field would force a handler
/// to reconstruct the members it did not touch, which is how a redacting handler silently drops a
/// tool's details.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolResultEdit {
    /// The replacement content.
    pub content: Option<Vec<dpi_ai_core::content::UserContentBlock>>,
    /// Tool-specific details for the UI.
    pub details: Option<JsonValue>,
    /// The replacement `structuredContent`.
    pub structured_content: Option<JsonValue>,
    /// Whether the result is an error.
    pub is_error: Option<bool>,
    /// Usage from the tool execution.
    pub usage: Option<dpi_ai_core::Usage>,
}

impl ToolResultEdit {
    /// Whether the handler changed nothing, which the host treats as "no reply".
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.content.is_none()
            && self.details.is_none()
            && self.structured_content.is_none()
            && self.is_error.is_none()
            && self.usage.is_none()
    }
}

/// What a handler returned.
///
/// [`ExtensionReply::None`] is the common case and is what a handler that only observed something
/// returns; it is a variant rather than `Option` so a match on a reply reads as one decision.
#[allow(clippy::large_enum_variant)]
// `Message` carries a whole transcript entry, which is much larger than the rest. A reply exists for
// one dispatch and is matched once, so boxing it would cost an allocation on the `message_end` path -
// the one a handler rewrites - to save bytes on a value that is dropped immediately.
#[derive(Clone, Debug, PartialEq)]
pub enum ExtensionReply {
    /// The handler only observed the event.
    None,
    /// Replace the transcript the request is built from. Valid on `context` and
    /// `context_with_system`.
    ///
    /// `AgentMessage`, not `dpi_ai_core::Message`: a handler is given the whole transcript and may
    /// return it unchanged, so the reply has to be able to carry every entry the event does. A
    /// narrower type would silently drop a bash execution or a compaction summary from a handler that
    /// only meant to inspect the conversation.
    Messages(Vec<dpi_agent::AgentMessage>),
    /// Answer a project-trust question.
    Trust(TrustAnswer),
    /// Block a tool call.
    Block(ToolCallVeto),
    /// Replace a tool result.
    ToolResult(ToolResultEdit),
    /// Replace a provider request's payload. Valid on `before_provider_request`.
    Payload(JsonValue),
    /// Add resource paths. Valid on `resources_discover`.
    Resources(ResourcePaths),
    /// Veto a turn boundary. Valid on `turn_end` and `agent_before_settle`.
    Veto {
        /// The reason a user reads.
        reason: Option<String>,
    },
    /// Request a session switch or fork be cancelled. Valid on the `session_before_*` events.
    Cancel {
        /// The reason a user reads.
        reason: Option<String>,
    },
    /// Replace the finished message. Valid on `message_end`, and the replacement must keep the
    /// original's role: rewriting which role wrote a message rewrites the conversation's shape.
    Message(dpi_agent::AgentMessage),
    /// A `before_agent_start` contribution: an optional injected message and an optional prompt
    /// override. Both are optional because a handler may do either, both, or neither.
    BeforeAgentStart(BeforeAgentStartReply),
    /// A rewrite or a consumption of submitted text. Valid on `input`.
    Input(crate::core::agent_session::extensions::InputDecision),
    /// Transcript entries a `turn_end` or `agent_before_settle` handler asked for, and whether it
    /// asked for one more request. Valid on those two events.
    ///
    /// A variant rather than a field on [`ExtensionReply::Veto`] because the two answers are
    /// different decisions: a veto refuses the boundary, this one accepts it and appends. dpi's
    /// `BoundaryResult` carries exactly these two members, both optional, which is why
    /// [`BoundaryEdit`] keeps `continue_run` optional instead of a `bool`.
    Boundary(BoundaryEdit),
    /// A `session_before_compact` answer.
    BeforeCompact(BeforeCompactReply),
    /// A `session_before_tree` answer.
    BeforeTree(BeforeTreeReply),
    /// What a `cache_warming_decision` handler decided.
    CacheWarming {
        /// The action the cache warmer takes.
        action: String,
    },
    /// What a `user_bash` handler chose instead of local execution.
    UserBash(JsonValue),
    /// The arguments a `tool_call` handler left in `event.input`. Valid on `tool_call`.
    ///
    /// dpi has no member for this: a `tool_call` handler edits the call by mutating `event.input` in
    /// place, and the caller's arguments object is the same object (`ToolCallEventResult` says so -
    /// "To modify arguments, mutate `event.input` in place instead"). A scripted handler's edit crosses
    /// as a value, so the event's `input` after the handler ran is what this carries; the host applies
    /// it to the call before the tool runs. Separate from [`ExtensionReply::Block`] because the two are
    /// different answers: a block refuses the call, and an input edit runs it differently.
    ToolCallInput(JsonValue),
}

/// What a boundary handler asked for, `BoundaryResult`.
///
/// `entries` is `Some` only when the handler named a list: dpi's `handlerResult?.entries !== undefined`
/// decides whether the running list is replaced, so an absent member keeps what an earlier handler
/// appended. The same holds for `continue_run`, which is why neither is a plain `bool`/`Vec`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BoundaryEdit {
    /// The entries to append, replacing whatever an earlier handler asked for.
    pub entries: Option<Vec<crate::core::agent_session::extensions::SessionBoundaryDraft>>,
    /// Whether the handler asked for one more request.
    pub continue_run: Option<bool>,
}

impl BoundaryEdit {
    /// Whether the handler named neither member, which the host treats as no opinion.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_none() && self.continue_run.is_none()
    }
}

/// What a `before_agent_start` handler contributed, `BeforeAgentStartEventResult`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BeforeAgentStartReply {
    /// A custom message to append to the run's starting messages.
    pub message: Option<crate::core::agent_session::extensions::ExtensionMessage>,
    /// The complete prompt text, which becomes the next handler's forced prompt.
    pub system_prompt: Option<String>,
    /// The `systemPromptOptions` object after the handler ran.
    ///
    /// The original hands the handler the live object, so an in-place edit
    /// (`event.systemPromptOptions.sections.tool_guidance = ...`) is the answer even when the handler
    /// returns nothing. The ported event crosses as JSON, and the prelude returns the edited event
    /// when it changed, so this carries that object back to the runner.
    pub system_prompt_options: Option<serde_json::Value>,
}

/// What a `session_before_compact` handler answered, `SessionBeforeCompactResult`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BeforeCompactReply {
    /// Whether the compaction is cancelled.
    pub cancel: bool,
    /// The reason a user reads.
    pub reason: Option<String>,
    /// A summary to use instead of asking a model for one, when the handler wrote plain text.
    pub summary: Option<String>,
    /// The full compaction the handler wrote, when it supplied one.
    pub compaction: Option<crate::core::agent_session::extensions::HandlerCompaction>,
}

impl BeforeCompactReply {
    /// The compaction the session applies, from either reply shape.
    #[must_use]
    pub fn into_handler_compaction(
        self,
    ) -> Option<crate::core::agent_session::extensions::HandlerCompaction> {
        self.compaction.or_else(|| {
            self.summary.map(
                |summary| crate::core::agent_session::extensions::HandlerCompaction {
                    summary,
                    first_kept_entry_id: String::new(),
                    tokens_before: 0.0,
                    usage: None,
                    details: None,
                },
            )
        })
    }
}

/// What a `session_before_tree` handler answered, `SessionBeforeTreeResult`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BeforeTreeReply {
    /// Whether the navigation is cancelled.
    pub cancel: bool,
    /// The reason a user reads.
    pub reason: Option<String>,
    /// A summary to use instead of asking a model for one, when the handler wrote plain text.
    pub summary: Option<String>,
    /// The full summary the handler wrote, when it supplied one.
    pub handler_summary: Option<crate::core::agent_session::extensions::HandlerSummary>,
    /// Replacement instructions for the summarizer.
    pub custom_instructions: Option<String>,
    /// Whether those instructions replace the default prompt.
    pub replace_instructions: Option<bool>,
    /// A label to attach to the summary entry.
    pub label: Option<String>,
}

impl BeforeTreeReply {
    /// The summary the session applies, from either reply shape.
    #[must_use]
    pub fn into_handler_summary(
        self,
    ) -> Option<crate::core::agent_session::extensions::HandlerSummary> {
        self.handler_summary.or_else(|| {
            self.summary.map(
                |summary| crate::core::agent_session::extensions::HandlerSummary {
                    summary,
                    details: None,
                    usage: None,
                },
            )
        })
    }
}

/// Additional resource paths an extension offers at startup.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResourcePaths {
    /// Extra skill directories.
    pub skill_paths: Vec<String>,
    /// Extra prompt-template directories.
    pub prompt_paths: Vec<String>,
    /// Extra theme directories.
    pub theme_paths: Vec<String>,
}

impl ResourcePaths {
    /// Whether the extension offered nothing, which the host treats as "no contribution".
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.skill_paths.is_empty() && self.prompt_paths.is_empty() && self.theme_paths.is_empty()
    }
}

impl ExtensionReply {
    /// The handler only observed the event.
    #[must_use]
    pub fn none() -> Self {
        Self::None
    }

    /// Whether the host should read this reply for the given event tag.
    ///
    /// The mapping is the original's, event by event. A reply that does not apply is ignored by the
    /// host rather than refused; this is that decision, in one place, so a caller can ask instead of
    /// guessing.
    #[must_use]
    pub fn applies_to(&self, event_tag: &str) -> bool {
        match self {
            ExtensionReply::None => true,
            ExtensionReply::Messages(_) => matches!(event_tag, "context" | "context_with_system"),
            ExtensionReply::Trust(_) => event_tag == "project_trust",
            ExtensionReply::Block(_) => event_tag == "tool_call",
            ExtensionReply::ToolResult(_) => event_tag == "tool_result",
            ExtensionReply::Payload(_) => event_tag == "before_provider_request",
            ExtensionReply::Resources(_) => event_tag == "resources_discover",
            ExtensionReply::Veto { .. } => matches!(event_tag, "turn_end" | "agent_before_settle"),
            ExtensionReply::Cancel { .. } => event_tag.starts_with("session_before_"),
            ExtensionReply::Message(_) => event_tag == "message_end",
            ExtensionReply::BeforeAgentStart(_) => event_tag == "before_agent_start",
            ExtensionReply::Input(_) => event_tag == "input",
            ExtensionReply::Boundary(_) => matches!(event_tag, "turn_end" | "agent_before_settle"),
            ExtensionReply::BeforeCompact(_) => event_tag == "session_before_compact",
            ExtensionReply::BeforeTree(_) => event_tag == "session_before_tree",
            ExtensionReply::CacheWarming { .. } => event_tag == "cache_warming_decision",
            ExtensionReply::UserBash(_) => event_tag == "user_bash",
            ExtensionReply::ToolCallInput(_) => event_tag == "tool_call",
        }
    }
}

/// The context a handler is given, which the original calls `ExtensionContext`.
///
/// The original's context is one object with 18 members, mixing what an extension reads
/// (`mode`, `cwd`, `is_idle`) with what it does (`abort`, `shutdown`, `compact`) and the UI. A trait
/// is the Rust shape that lets a host supply its own answers without an extension depending on the
/// host's concrete type: the four members an extension needs to *decide* are required, and the rest
/// are defaulted so a minimal host can exist.
///
/// The UI members (`ui` dialogs, `setEditorComponent`, `setHeader`, `setStatus`, `setWidget`, ...) are
/// not modelled here: the JavaScript bridge exposes only `ctx.ui.notify`, so an extension that asks
/// for a dialog fails at the call even where `hasUI` is true. `docs/REMAINING.md` records the gap and
/// what mounting it needs.
pub trait ExtensionHost: Send + Sync {
    /// Where the agent is running.
    fn mode(&self) -> crate::extensions::ExtensionMode;

    /// The current working directory.
    fn cwd(&self) -> &str;

    /// Whether the agent is idle, meaning not streaming.
    fn is_idle(&self) -> bool;

    /// Whether project-local trust is active for this context.
    fn is_project_trusted(&self) -> bool;

    /// Abort the current agent operation, if one is running.
    fn abort(&self) {}

    /// Whether messages are queued behind the running one.
    fn has_pending_messages(&self) -> bool {
        false
    }

    /// The current effective system prompt.
    fn system_prompt(&self) -> &str {
        ""
    }

    /// The current thinking level's wire spelling, when the runtime provides one.
    fn thinking_level(&self) -> Option<&str> {
        None
    }

    /// The session's id, when the host has a transcript store.
    ///
    /// Read by `resolveSpawnContext` so a command can name the session it ran in, and by an extension
    /// that wants its own entries attributed. A default rather than a required member because a host
    /// with no session - a test, a one-shot `Agent` - has none.
    fn session_id(&self) -> Option<&str> {
        None
    }

    /// The session's file, when the session is persisted.
    fn session_file(&self) -> Option<&str> {
        None
    }

    /// The model a request would use, as `(provider, model id)`.
    ///
    /// `resolveSpawnContext` exports it as `DPI_PROVIDER`/`DPI_MODEL`, which is how a command tells a
    /// script which model is driving it.
    fn model(&self) -> Option<(&str, &str)> {
        None
    }
}

/// A Rust extension.
///
/// This is the whole contract: one method, receiving every event by tag. An extension that only cares
/// about two events matches on those variants and returns [`ExtensionReply::none`] for the rest, which
/// is the same shape the original's per-event `on` registration has, without 32 trait methods.
///
/// ## Why one method and not 32
///
/// The original's 32 `on` overloads are inference syntax, not structure: every one of them registers
/// into the same event table. A single method is what that table is, and it means adding an event
/// does not break a downstream extension.
///
/// ## Async
///
/// `on_event` is async because the original's handlers return `Promise`, and an extension that reads a
/// file or asks a question must be able to await. It takes `&mut self` so an extension may keep state
/// across events, which a per-event registry in the original achieves with closures.
#[async_trait::async_trait]
pub trait Extension: Send + Sync {
    /// The extension's name, which the host uses in errors and diagnostics.
    fn name(&self) -> &str;

    /// The file the extension was loaded from, which a host attributes registrations to.
    ///
    /// The default is the name: a compiled extension is its own source. A scripted one overrides it
    /// with the path it was loaded from, matching the original's `extension.path`.
    fn path(&self) -> &str {
        self.name()
    }

    /// Handle one event.
    ///
    /// Returning an error aborts the event dispatch for this extension only; the original reports a
    /// throwing handler to stderr and continues with the others, and the host does the same with an
    /// [`ExtensionError`].
    async fn on_event(
        &mut self,
        event: &crate::extensions::ExtensionEvent,
        host: &dyn ExtensionHost,
    ) -> Result<ExtensionReply, ExtensionError>;

    /// How many handlers this extension has for `tag`.
    ///
    /// dpi's handler table is per extension and per event, and one extension may register several
    /// handlers for the same event. A compiled extension's [`Self::on_event`] *is* its one handler, so
    /// the default answers `1`; a scripted extension overrides this with its real table, which is what
    /// makes the host's `hasHandlers(tag)` skip real work when nobody is listening.
    fn handler_count(&self, _tag: &str) -> usize {
        1
    }

    /// Handle the event with this extension's handler at `index`, for the events whose handlers edit.
    ///
    /// dpi rebuilds the event between handlers, because one handler's answer is the next one's input.
    /// A host that dispatches such an event one handler at a time calls this instead of
    /// [`Self::on_event`]; `None` means the extension has no handler at that index. The default runs
    /// the whole extension at index `0`, which is correct for an extension that has exactly one
    /// handler and is refused rather than silently repeated for one that has more.
    async fn on_event_at(
        &mut self,
        event: &crate::extensions::ExtensionEvent,
        host: &dyn ExtensionHost,
        index: usize,
    ) -> Option<Result<ExtensionReply, ExtensionError>> {
        if index == 0 {
            Some(self.on_event(event, host).await)
        } else {
            None
        }
    }

    /// Calls a tool this extension registered, with its arguments, answering the tool's own result.
    ///
    /// This is the `execute` half of a registered tool: dpi keeps the function on the extension and the
    /// host calls it by name when the model asks for the tool, so the call is a request to the
    /// extension rather than something the host can do for it.
    ///
    /// `None` means this extension cannot be called that way, which is the default: a compiled
    /// extension's tools are Rust values it registers with the session itself, so nothing about them
    /// is a name the host could call back into. An extension that answers `Some` owns that name.
    async fn call_tool(
        &mut self,
        _tool: &str,
        _parameters: &dpi_ai_core::JsonValue,
    ) -> Option<Result<dpi_ai_core::JsonValue, ExtensionError>> {
        None
    }

    /// Runs a command this extension registered, `/name <args>`, answering the handler's result.
    ///
    /// What a user sees is what the handler reported through `ctx.ui.notify`, not the return value;
    /// the answer is kept because a handler may return one. `None` is the same refusal as
    /// [`Self::call_tool`]'s.
    async fn call_command(
        &mut self,
        _name: &str,
        _args: &str,
    ) -> Option<Result<dpi_ai_core::JsonValue, ExtensionError>> {
        None
    }

    /// Runs the renderer this extension registered for `kind`/`name`, answering its render tree.
    ///
    /// `kind` is `"message"`, `"entry"` or `"tool"` - the three tables dpi's `registerMessageRenderer`,
    /// `registerEntryRenderer` and `registerToolRenderer` write into - and `name` is the custom type,
    /// entry type or tool name the renderer was registered for. `payload` is the message/entry object
    /// the original passes the renderer; `options` carries `expanded`, `outputPad` and the `width` the
    /// row will be drawn at.
    ///
    /// The answer is the component's *tree* - the shape of what the renderer built, as JSON:
    /// `{"kind":"text",…}`, `{"kind":"box",…,"children":[…]}` and so on, which
    /// `components::extension_render_tree` turns into `dpi_tui` components. It is not lines, so the row
    /// re-renders at whatever width the transcript is drawn at.
    ///
    /// `Ok(None)` is "no row of my own": no renderer of that name, the renderer returned `undefined`,
    /// or it threw. All three draw the host's default row, which is what dpi's `CustomMessageComponent`
    /// does with a renderer that has no opinion. `Err` is the extension's own failure - a thread that
    /// is gone - which a caller reports and then draws the default row for too.
    ///
    /// Synchronous because the interactive mode asks for a row during a synchronous render pass: a
    /// JavaScript extension answers by blocking on its own thread's channel, not by awaiting a task.
    fn render_ui(
        &mut self,
        _kind: &str,
        _name: &str,
        _payload: &dpi_ai_core::JsonValue,
        _options: &dpi_ai_core::JsonValue,
    ) -> Result<Option<dpi_ai_core::JsonValue>, ExtensionError> {
        Ok(None)
    }

    /// Delivers one key sequence to this extension's custom component of `kind`, `__runInput`.
    ///
    /// A custom editor owns its input: `setEditorComponent` installs a component whose
    /// `handleInput(data)` decides what a keystroke means. The default answers `Ok(None)` - a compiled
    /// extension's editor is a Rust component it mounts itself - and a scripted one asks its VM.
    fn input_ui(
        &mut self,
        _kind: &str,
        _input: &str,
    ) -> Result<Option<dpi_ai_core::JsonValue>, ExtensionError> {
        Ok(None)
    }

    /// The names this extension has a renderer for, in `kind` (`"message"`, `"entry"` or `"tool"`).
    ///
    /// Lets a host skip a round trip for a row it knows will answer `None`. The default is empty: a
    /// compiled extension's rows are Rust components it mounts itself, so nothing about them is a name
    /// a host could ask for.
    fn renderer_types(&mut self, _kind: &str) -> Vec<String> {
        Vec::new()
    }
}

/// A handler failure, which the host reports rather than propagating.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionError {
    /// The extension's name.
    pub extension: String,
    /// The file it was loaded from, when the failure came from a scripted extension.
    ///
    /// The original's `showExtensionError` labels the row with `error.extensionPath`, so the
    /// interactive mode prints this rather than the name when it has it.
    pub path: Option<String>,
    /// The event that failed.
    pub event: String,
    /// What went wrong, as a user reads it.
    pub message: String,
    /// The handler's JavaScript stack, when the failure happened inside one.
    ///
    /// The original keeps it beside the message (`err.stack`) and draws it under the error row; it is
    /// never folded into `message`, so a log line stays one sentence.
    pub stack: Option<String>,
}

impl ExtensionError {
    /// A failure of `extension` while handling `event`.
    #[must_use]
    pub fn new(
        extension: impl Into<String>,
        event: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            extension: extension.into(),
            path: None,
            event: event.into(),
            message: message.into(),
            stack: None,
        }
    }

    /// The same failure, labelled with the file it came from.
    #[must_use]
    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    /// The same failure, carrying the handler's stack.
    #[must_use]
    pub fn with_stack(mut self, stack: Option<String>) -> Self {
        self.stack = stack.filter(|stack| !stack.is_empty());
        self
    }
}

impl std::fmt::Display for ExtensionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "extension {} failed handling {}: {}",
            self.extension, self.event, self.message
        )
    }
}

impl std::error::Error for ExtensionError {}
