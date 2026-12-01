// Extension hosting: which events the session dispatches, what it asks of a runner, and what a
// boundary handler may do.
//
// The original's `ExtensionRunner` is a 3,000-line class that owns the extension list, the command
// table, the MCP servers, the UI context and the tool registrations. The session only *asks* it
// things, and those questions are the seam: this module states them as a trait so the runner's own
// slice can implement it, and provides the no-extension implementation the session needs when the
// user has none.
//
// ## What the session asks, and why each question has to cross the seam
//
//   * `emit` - every agent event, so a handler can observe or veto. Sequential, in extension order.
//   * `has_handlers` - whether an event has any handler, which is what lets a session skip the whole
//     conversion when nobody is listening. Without it, every turn would build eight event payloads
//     for an empty table.
//   * `emit_boundary` - `turn_end` and `agent_before_settle`, whose reply may append transcript
//     entries and ask for one more request. Unlike `emit`, it needs a preview of the context those
//     entries would produce, so the runner is handed a closure.
//   * `emit_message_end` - `message_end` may replace the message, which is why it is not `emit`.
//   * `emit_before_agent_start` - the one event that may replace the prompt itself.
//   * `commands` - an extension command is dispatched *instead of* a prompt, before any model work.
//   * `registered_tools` - the tool definitions extensions bring.
//
// ## Boundary drafts
//
// A boundary handler does not mutate the session; it returns a list of drafts, and the session applies
// them. That indirection exists because the handler needs to know whether the result *can* continue a
// run: a `compaction` draft changes what the next request contains, and a handler that appends one
// without leaving a user or tool-result tail would ask for a request the provider would reject. So the
// session applies the drafts to a preview copy and answers `can_continue`, and the runner passes that
// preview to the handler before the handler decides.

use std::sync::Arc;

use pi_agent::AgentMessage;
use pi_ai_core::{JsonValue, Usage};

use crate::core::agent_session::config::{PromptOptionsState, RunTrigger};
use crate::core::agent_session::seams::SessionEntry;
use crate::extensions::event::AgentActivityOutcome;
use crate::extensions::{
    ExtensionError, ExtensionEvent, ExtensionHost, ExtensionMode, ExtensionReply,
};
use crate::messages::MessageContent;

/// A transcript entry a boundary handler asked for, `SessionBoundaryDraft`.
///
/// A draft, not an entry: it has no id and no parent, because the session decides where it lands.
/// A compaction draft is the interesting case - it can be self-retaining
/// (`first_kept_entry_id: None`), which is how a handler that summarized everything it wanted to
/// keep writes its own boundary.
#[derive(Clone, Debug, PartialEq)]
pub enum SessionBoundaryDraft {
    /// An extension's own data entry, which reaches no request.
    Custom {
        /// The extension's type name.
        custom_type: String,
        /// Its payload.
        data: Option<JsonValue>,
    },
    /// A message an extension injects into the conversation.
    CustomMessage {
        /// The extension's type name.
        custom_type: String,
        /// The body.
        content: MessageContent,
        /// Whether the user sees it.
        display: bool,
        /// Whatever the extension attached for its renderer.
        details: Option<JsonValue>,
    },
    /// A replacement or omission of an earlier entry's content.
    ContextEdit {
        /// The entry being edited.
        target_id: String,
        /// `Some` replaces its content, `None` omits it from model context.
        replacement: Option<JsonValue>,
    },
    /// A compaction boundary the handler wrote itself.
    Compaction {
        /// The summary.
        summary: String,
        /// The first entry kept verbatim; `None` keeps nothing before the boundary.
        first_kept_entry_id: Option<String>,
        /// Whatever the handler attached for its renderer.
        details: Option<JsonValue>,
        /// Usage from the request that produced the summary.
        usage: Option<Usage>,
    },
}

/// What a boundary's drafts would produce, `BoundaryContextPreview`.
///
/// `can_continue` is the answer a handler reads: whether a request made from this context would be
/// legal. It is `false` for a context whose last message is an assistant response (nothing left to
/// answer) and for one with no non-system message at all.
#[derive(Clone, Debug, PartialEq)]
pub struct BoundaryContextPreview {
    /// The entries the previewed projection holds.
    pub context_entries: Vec<SessionEntry>,
    /// Their messages.
    pub context_messages: Vec<AgentMessage>,
    /// The same conversation as an LLM reads it.
    pub llm_messages: Vec<pi_ai_core::Message>,
    /// Messages queued behind the running turn.
    pub pending_messages: Vec<AgentMessage>,
    /// Whether a request made from this context would be legal.
    pub can_continue: bool,
}

/// What a boundary handler returned, `BoundaryResult`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BoundaryResult {
    /// The entries to append, in order.
    pub entries: Vec<SessionBoundaryDraft>,
    /// Whether the handler asked for one more request.
    pub continue_run: bool,
}

/// What `before_agent_start` returned, `BeforeAgentStartEventResult` plus the run's options.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BeforeAgentStartResult {
    /// A custom message to append to the run's starting messages.
    pub message: Option<ExtensionMessage>,
    /// The exact prompt text a handler forced, when it did.
    pub system_prompt: Option<String>,
    /// The prompt options after every handler ran, which is what the run uses.
    pub system_prompt_options: PromptOptionsState,
}

/// A message an extension asks the session to inject.
#[derive(Clone, Debug, PartialEq)]
pub struct ExtensionMessage {
    /// The extension's type name.
    pub custom_type: String,
    /// The body.
    pub content: MessageContent,
    /// Whether the user sees it.
    pub display: bool,
    /// Whatever the extension attached for its renderer.
    pub details: Option<JsonValue>,
}

/// What an `input` handler decided, `InputEventResult`.
#[derive(Clone, Debug, PartialEq)]
pub enum InputDecision {
    /// Leave the text alone.
    Continue,
    /// Replace it, and its images.
    Transform {
        /// The replacement text.
        text: String,
        /// Replacement images; absent keeps the originals.
        images: Option<Vec<pi_ai_core::ImageContent>>,
    },
    /// Consume it: no prompt follows.
    Handled,
}

/// What a `session_before_compact` handler returned, `SessionBeforeCompactResult`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BeforeCompactResult {
    /// Whether to cancel the compaction.
    pub cancel: bool,
    /// A compaction the handler wrote, which replaces the summarization call.
    pub compaction: Option<HandlerCompaction>,
}

/// A compaction a handler wrote.
#[derive(Clone, Debug, PartialEq)]
pub struct HandlerCompaction {
    /// The summary.
    pub summary: String,
    /// The first entry kept verbatim.
    pub first_kept_entry_id: String,
    /// The context size it replaced.
    pub tokens_before: f64,
    /// Usage, when the handler made a request of its own.
    pub usage: Option<Usage>,
    /// Whatever it attached for its renderer.
    pub details: Option<JsonValue>,
}

/// What a `session_before_tree` handler returned, `SessionBeforeTreeResult`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BeforeTreeResult {
    /// Whether to cancel the navigation.
    pub cancel: bool,
    /// A summary the handler wrote, which replaces the summarization call.
    pub summary: Option<HandlerSummary>,
    /// Replacement instructions for the summarizer.
    pub custom_instructions: Option<String>,
    /// Whether those instructions replace the default prompt.
    pub replace_instructions: Option<bool>,
    /// A label to attach to the summary entry.
    pub label: Option<String>,
}

/// A branch summary a handler wrote.
#[derive(Clone, Debug, PartialEq)]
pub struct HandlerSummary {
    /// The summary text.
    pub summary: String,
    /// Whatever the handler attached for its renderer.
    pub details: Option<JsonValue>,
    /// Usage, when the handler made a request of its own.
    pub usage: Option<Usage>,
}

/// An extension command, as the session dispatches it.
///
/// A closure rather than a trait object because a command's body is the extension's business and the
/// session only calls it. The context a command runs with is the host's `ExtensionHost`, which is what
/// `ctx.compact()`, `ctx.setModel()` and `ctx.sendMessage()` reach through.
pub type CommandHandler = Arc<dyn Fn(String, &dyn ExtensionHost) -> CommandFuture + Send + Sync>;

/// The future a command returns.
pub type CommandFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>;

/// One registered command.
#[derive(Clone)]
pub struct RegisteredCommand {
    /// The name without the leading slash, which is what the user types.
    pub name: String,
    /// The one-line description the command list shows.
    pub description: String,
    /// The kind of source, for diagnostics: `extension` for one an extension registered.
    pub source: String,
    /// Where the command came from, which is the registering extension's own `SourceInfo`.
    ///
    /// `RegisteredCommand.sourceInfo` in the original: a command list reports it so a client can show
    /// the file, scope and package a command belongs to, rather than a label the host invented.
    pub source_info: crate::core::source_info::SourceInfo,
    /// The handler.
    pub handler: CommandHandler,
    /// The command's argument completions, when its extension registered `getArgumentCompletions`.
    ///
    /// The original hands this function straight to the palette row it builds for the command, and
    /// the editor asks it while the user types. A command without one is `None`, which is the same
    /// thing as a completer that always answers `null`.
    pub argument_completions: Option<crate::extensions::js::completions::CompletionFn>,
}

impl std::fmt::Debug for RegisteredCommand {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RegisteredCommand")
            .field("name", &self.name)
            .field("source", &self.source)
            .field("source_info", &self.source_info)
            .field(
                "argument_completions",
                &self.argument_completions.is_some(),
            )
            .finish()
    }
}

/// Where a command's text was dispatched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandOutcome {
    /// An extension command ran; no prompt follows.
    Handled,
    /// No command of that name exists.
    Unknown,
}

/// The extension questions a session asks, `ExtensionRunner`'s surface.
///
/// Every method that emits an event takes `&self` and the event by reference: the runner owns its
/// extension list behind its own synchronisation, because a handler may register another extension or
/// a tool while it runs.
#[async_trait::async_trait]
pub trait ExtensionRuntime: Send + Sync {
    /// Dispatches one event, collecting failures instead of propagating them.
    ///
    /// The result carries the replies so the caller may apply the last one that applies. An empty
    /// vector means no handler had an opinion.
    async fn emit(
        &self,
        event: &ExtensionEvent,
        host: &dyn ExtensionHost,
    ) -> Result<Vec<ExtensionReply>, Vec<ExtensionError>>;

    /// Whether any extension handles this event tag.
    fn has_handlers(&self, tag: &str) -> bool;

    /// Lets an extension decide whether a cache refresh goes ahead, `emitCacheWarmingDecision`.
    ///
    /// The policy's own action is the fallback, exactly like the original's
    /// `emitCacheWarmingDecision(event) ?? event.action`: no handler, or a handler with no opinion,
    /// leaves the refresh as the cost model decided it.
    async fn cache_warming_decision(
        &self,
        event: &crate::core::cache_warmer::CacheWarmingDecisionEvent,
    ) -> crate::core::cache_warmer::CacheWarmingAction {
        event.action
    }

    /// Dispatches a boundary event, handing the handler a preview of its own drafts.
    async fn emit_boundary(
        &self,
        event: &ExtensionEvent,
        host: &dyn ExtensionHost,
        preview: BoundaryPreviewFn<'_>,
    ) -> BoundaryResult;

    /// Dispatches `message_end`, which may replace the message.
    ///
    /// `None` means no handler replaced it, which is the common case and the reason this is not
    /// `emit`: a replacement has to be applied in place so the agent's stored object, the persisted
    /// entry and every later event agree.
    async fn emit_message_end(
        &self,
        message: &AgentMessage,
        host: &dyn ExtensionHost,
    ) -> Option<AgentMessage>;

    /// Dispatches `tool_result`, which may partially replace the result.
    ///
    /// The event is threaded through the handlers in registration order, so a later handler sees an
    /// earlier one's redaction - the original builds one `currentEvent` and passes it along. `None`
    /// means no handler changed anything, which is the common case and the reason this is not `emit`:
    /// a partial replacement has to be applied member by member, and the members a handler left
    /// alone must keep the tool's own values.
    async fn emit_tool_result(
        &self,
        event: &crate::extensions::ToolResultFields<'_>,
        host: &dyn ExtensionHost,
    ) -> Option<crate::extensions::ToolResultEdit>;

    /// Dispatches `before_agent_start` and merges every handler's contribution.
    async fn emit_before_agent_start(
        &self,
        trigger: &RunTrigger,
        options: &PromptOptionsState,
        host: &dyn ExtensionHost,
    ) -> BeforeAgentStartResult;

    /// Dispatches `input`, which may rewrite or consume the text.
    async fn emit_input(
        &self,
        text: &str,
        images: &[pi_ai_core::ImageContent],
        source: &str,
        streaming_behavior: Option<&str>,
        host: &dyn ExtensionHost,
    ) -> InputDecision;

    /// Dispatches `session_before_compact`.
    async fn emit_before_compact(
        &self,
        preparation: &crate::core::agent_session::seams::CompactionPreparation,
        branch: &[SessionEntry],
        custom_instructions: Option<&str>,
        reason: &str,
        will_retry: bool,
        host: &dyn ExtensionHost,
    ) -> BeforeCompactResult;

    /// Dispatches `session_before_tree`.
    async fn emit_before_tree(
        &self,
        target_id: &str,
        old_leaf_id: Option<&str>,
        common_ancestor_id: Option<&str>,
        entries_to_summarize: &[SessionEntry],
        user_wants_summary: bool,
        host: &dyn ExtensionHost,
    ) -> BeforeTreeResult;

    /// Answers the extension-provided resource paths offered at startup.
    async fn emit_resources_discover(
        &self,
        cwd: &str,
        reason: &str,
        host: &dyn ExtensionHost,
    ) -> ResourcePaths;

    /// One registered command by its bare name.
    fn command(&self, name: &str) -> Option<RegisteredCommand>;

    /// Every registered command, in registration order.
    fn commands(&self) -> Vec<RegisteredCommand>;

    /// The tool definitions extensions registered.
    fn registered_tools(&self) -> Vec<crate::core::agent_session::tools::ToolDefinition>;

    /// The flag values extensions read, so a reload can carry them over.
    fn flag_values(&self) -> Vec<(String, JsonValue)>;

    /// The MCP servers extensions registered, `pi.getMcpServers()`.
    ///
    /// The MCP extension asks this at `session_start` and on every `mcp_servers_change`: it is how a
    /// server an extension contributed is connected next to the ones `mcp.json` defines. A runtime
    /// with no registry answers nothing, which is what `NoExtensions` has.
    fn mcp_servers(&self) -> Vec<crate::mcp_servers::RegisteredMcpServer> {
        Vec::new()
    }

    /// Reports a diagnostic through the same channel `ctx.ui.notify` uses, and says whether a UI
    /// drew it.
    ///
    /// A Rust-side extension host (the MCP session is the one today) has lines of its own that the
    /// original raises through the extension API, so they belong on that channel: an interactive run
    /// draws them as status lines and a headless one writes them out. `false` means nothing was drawn.
    fn notify_extension(&self, _message: &str, _level: &str) -> bool {
        false
    }

    /// Reports a handler failure through the runner's error listener.
    fn report_error(&self, error: ExtensionError);

    /// Marks every captured context stale after a reload or a session replacement.
    fn invalidate(&self, reason: &str);

    /// Reports MCP servers an extension declared but nobody started.
    fn report_unhandled_mcp_servers(&self);

    /// The mode and UI the runner was bound with.
    ///
    /// A runner is told its mode once and answers it afterwards, which is why this is not a parameter
    /// to `emit`: a handler asking `ctx.mode` must see the same answer as the dispatch did.
    fn mode(&self) -> ExtensionMode;
}

/// The closure a boundary dispatch uses to ask for a preview, `BoundaryPreviewFn`.
pub type BoundaryPreviewFn<'a> =
    &'a (dyn Fn(&[SessionBoundaryDraft]) -> BoundaryContextPreview + Send + Sync);

/// Additional resource paths an extension offered at startup, `ResourceExtensionPaths`' input.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResourcePaths {
    /// Extra skill directories, each with the extension that offered it.
    pub skill_paths: Vec<OfferedPath>,
    /// Extra prompt-template directories.
    pub prompt_paths: Vec<OfferedPath>,
    /// Extra theme directories.
    pub theme_paths: Vec<OfferedPath>,
}

impl ResourcePaths {
    /// Whether nothing was offered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.skill_paths.is_empty() && self.prompt_paths.is_empty() && self.theme_paths.is_empty()
    }
}

/// One path an extension offered, with where it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OfferedPath {
    /// The path.
    pub path: String,
    /// The extension's file, which the label is derived from.
    pub extension_path: String,
}

impl OfferedPath {
    /// The one-line source label a diagnostic shows, `getExtensionSourceLabel`.
    ///
    /// A synthetic path - one the runner invented for an inline extension, spelled `<…>` - keeps its
    /// shape with the brackets removed, so two inline extensions stay distinguishable. A real file
    /// contributes its stem without the `.ts`/`.js` suffix.
    #[must_use]
    pub fn source_label(&self) -> String {
        if is_synthetic_path(&self.extension_path) {
            let cleaned: String = self
                .extension_path
                .chars()
                .filter(|character| *character != '<' && *character != '>')
                .collect();
            return format!("extension:{cleaned}");
        }
        let stem = self
            .extension_path
            .rsplit('/')
            .next()
            .unwrap_or(&self.extension_path);
        let stem = stem
            .strip_suffix(".ts")
            .or_else(|| stem.strip_suffix(".js"))
            .unwrap_or(stem);
        format!("extension:{stem}")
    }

    /// The directory relative references resolve against, or `None` for a synthetic path.
    #[must_use]
    pub fn base_dir(&self) -> Option<String> {
        if is_synthetic_path(&self.extension_path) {
            return None;
        }
        self.extension_path
            .rsplit_once('/')
            .map(|(dir, _)| dir.to_owned())
    }
}

/// Whether a path is one the runner invented rather than one on disk, `isSyntheticPath`.
///
/// The original's built-in prefixes all start with a `<`, which no real path does.
#[must_use]
pub fn is_synthetic_path(path: &str) -> bool {
    path.starts_with('<')
}

/// A runtime with no extensions: every question answered as an empty table.
///
/// This is the honest answer for a session with no extensions, not a stub of the real runner: Pi's own
/// runner answers exactly this way for an empty extension list (no handlers, no commands, no tools),
/// and the session's skip-the-conversion checks then take their cheap path. It exists so a caller with
/// no extensions does not have to write twenty methods that all answer "nothing".
pub struct NoExtensions {
    mode: ExtensionMode,
}

impl NoExtensions {
    /// A runtime for the given mode.
    #[must_use]
    pub fn new(mode: ExtensionMode) -> Self {
        Self { mode }
    }
}

#[async_trait::async_trait]
impl ExtensionRuntime for NoExtensions {
    async fn emit(
        &self,
        _event: &ExtensionEvent,
        _host: &dyn ExtensionHost,
    ) -> Result<Vec<ExtensionReply>, Vec<ExtensionError>> {
        Ok(Vec::new())
    }

    fn has_handlers(&self, _tag: &str) -> bool {
        false
    }

    async fn emit_boundary(
        &self,
        _event: &ExtensionEvent,
        _host: &dyn ExtensionHost,
        _preview: BoundaryPreviewFn<'_>,
    ) -> BoundaryResult {
        BoundaryResult::default()
    }

    async fn emit_message_end(
        &self,
        _message: &AgentMessage,
        _host: &dyn ExtensionHost,
    ) -> Option<AgentMessage> {
        None
    }

    async fn emit_tool_result(
        &self,
        _event: &crate::extensions::ToolResultFields<'_>,
        _host: &dyn ExtensionHost,
    ) -> Option<crate::extensions::ToolResultEdit> {
        None
    }

    async fn emit_before_agent_start(
        &self,
        _trigger: &RunTrigger,
        options: &PromptOptionsState,
        _host: &dyn ExtensionHost,
    ) -> BeforeAgentStartResult {
        BeforeAgentStartResult {
            message: None,
            system_prompt: None,
            system_prompt_options: options.clone(),
        }
    }

    async fn emit_input(
        &self,
        _text: &str,
        _images: &[pi_ai_core::ImageContent],
        _source: &str,
        _streaming_behavior: Option<&str>,
        _host: &dyn ExtensionHost,
    ) -> InputDecision {
        InputDecision::Continue
    }

    async fn emit_before_compact(
        &self,
        _preparation: &crate::core::agent_session::seams::CompactionPreparation,
        _branch: &[SessionEntry],
        _custom_instructions: Option<&str>,
        _reason: &str,
        _will_retry: bool,
        _host: &dyn ExtensionHost,
    ) -> BeforeCompactResult {
        BeforeCompactResult::default()
    }

    async fn emit_before_tree(
        &self,
        _target_id: &str,
        _old_leaf_id: Option<&str>,
        _common_ancestor_id: Option<&str>,
        _entries_to_summarize: &[SessionEntry],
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

    fn command(&self, _name: &str) -> Option<RegisteredCommand> {
        None
    }

    fn commands(&self) -> Vec<RegisteredCommand> {
        Vec::new()
    }

    fn registered_tools(&self) -> Vec<crate::core::agent_session::tools::ToolDefinition> {
        Vec::new()
    }

    fn flag_values(&self) -> Vec<(String, JsonValue)> {
        Vec::new()
    }

    fn report_error(&self, _error: ExtensionError) {}

    fn invalidate(&self, _reason: &str) {}

    fn report_unhandled_mcp_servers(&self) {}

    fn mode(&self) -> ExtensionMode {
        self.mode
    }
}

/// The activity outcome a `turn_end` or `agent_before_settle` handler is told, widened to the
/// extension contract's spelling.
///
/// The session tracks the outcome itself ([`Maintenance`]) because a run's outcome is decided from the
/// assistant message's stop reason, and `pi-agent` does not model that as an event payload.
#[must_use]
pub fn activity_outcome(stop: pi_ai_core::StopReason) -> AgentActivityOutcome {
    match stop {
        pi_ai_core::StopReason::Aborted => AgentActivityOutcome::Aborted,
        pi_ai_core::StopReason::Error => AgentActivityOutcome::Error,
        _ => AgentActivityOutcome::Completed,
    }
}
