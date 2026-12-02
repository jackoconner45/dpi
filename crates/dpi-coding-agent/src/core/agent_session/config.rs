// What a session is constructed from, and the small option and result types its public methods take.
//
// `AgentSessionConfig` in the original is one object of fifteen members, of which six carry another
// class the session keeps for its whole life and the rest are policy. The dependencies are traits
// ([`crate::core::agent_session::seams`]) because three of the classes they stand for are being ported
// beside this module; the policy members are values, because a policy is data.
//
// ## Why `scoped_models` is not a `Vec<Model>`
//
// A `--models` entry may carry the thinking level the user wants for that model, and the selector
// shows it. Keeping the level beside the model is the original's shape and the only place the
// association exists.

use std::sync::Arc;

use dpi_ai_core::Model;

use crate::core::agent_session::seams::{
    BranchSummarizer, BugReporter, CacheWarmer, Compactor, ContextFile, ModelCatalog,
    ResourceProvider, ScopedModel, SessionExporter, SessionStore, SettingsStore, Skill,
    ThemeNameExists,
};
use crate::extensions::ExtensionMode;

/// Why a compaction ran, `compaction_start`'s and `compaction_end`'s `reason`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactionReason {
    /// A user or an extension asked for it.
    Manual,
    /// The context crossed the configured threshold.
    Threshold,
    /// A request overflowed the model's window.
    Overflow,
}

impl CompactionReason {
    /// The wire spelling, which is the original's literal.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            CompactionReason::Manual => "manual",
            CompactionReason::Threshold => "threshold",
            CompactionReason::Overflow => "overflow",
        }
    }
}

/// What a run was started from, `BeforeAgentStartTrigger`.
///
/// Two members, exactly as the original: a user message (with its images) or an extension's custom
/// message that asked for a turn. The session's `before_agent_start` handler sees which one, because
/// a handler that rewrites the prompt must not rewrite an extension's message.
#[derive(Clone, Debug)]
pub enum RunTrigger {
    /// A user's prompt, after skill and template expansion.
    User {
        /// The expanded prompt text.
        prompt: String,
        /// Image attachments, before normalization.
        images: Vec<dpi_ai_core::ImageContent>,
    },
    /// An extension's custom message that asked for a turn.
    Custom {
        /// The message, already built.
        message: CryptoCustomMessage,
    },
}

/// A custom message, in the shape the session builds and persists.
///
/// Aliased rather than restated: [`crate::messages::CustomMessage`] is the same four members the
/// original's `CustomMessage` carries, and the session's `send_custom_message` takes exactly that.
pub type CryptoCustomMessage = crate::messages::CustomMessage;

/// Where a prompt came from, `InputSource`.
///
/// An extension's `input` handler sees it, which is how an extension that rewrites typed text leaves
/// another extension's `sendUserMessage` alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputSource {
    /// Typed in the UI.
    Interactive,
    /// Sent by an extension.
    Extension,
    /// Sent by RPC.
    Rpc,
}

impl InputSource {
    /// The wire spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            InputSource::Interactive => "interactive",
            InputSource::Extension => "extension",
            InputSource::Rpc => "rpc",
        }
    }
}

/// How a prompt that arrived while the agent was running was queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamingBehavior {
    /// Deliver after the current turn's tool calls, interrupting the loop.
    Steer,
    /// Deliver only once the agent would otherwise stop.
    FollowUp,
}

impl StreamingBehavior {
    /// The wire spelling, which is also the original's option value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            StreamingBehavior::Steer => "steer",
            StreamingBehavior::FollowUp => "followUp",
        }
    }
}

/// How an accepted prompt was dispatched, which RPC reports back to its client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptDisposition {
    /// An extension command handled it; nothing was queued.
    Handled,
    /// It was queued behind the running turn.
    Queued,
    /// It started a run.
    Started,
}

/// A disposition for a call that either queued or was handled, `QueuedInputDisposition`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueuedInputDisposition {
    /// An extension handled it.
    Handled,
    /// It was queued.
    Queued,
}

/// Options for [`AgentSession::prompt`], `PromptOptions`.
#[derive(Clone, Default)]
pub struct PromptOptions {
    /// Whether to dispatch extension commands and expand skill and template commands. Default `true`.
    pub expand_prompt_templates: Option<bool>,
    /// Image attachments.
    pub images: Vec<dpi_ai_core::ImageContent>,
    /// How to queue the message while the agent is running. Required in that case.
    pub streaming_behavior: Option<StreamingBehavior>,
    /// Where the input came from. Defaults to [`InputSource::Interactive`].
    pub source: Option<InputSource>,
    /// Observes how an accepted prompt was dispatched; not called when the prompt was refused.
    ///
    /// The original takes a closure; Rust cannot await one across the preflight, so this is a
    /// callback invoked synchronously at the same two points the original calls its hook.
    pub preflight: Option<Arc<dyn Fn(PromptDisposition) + Send + Sync>>,
}

impl std::fmt::Debug for PromptOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PromptOptions")
            .field("expand_prompt_templates", &self.expand_prompt_templates)
            .field("images", &self.images.len())
            .field("streaming_behavior", &self.streaming_behavior)
            .field("source", &self.source)
            .field("preflight", &self.preflight.is_some())
            .finish()
    }
}

impl PromptOptions {
    /// Whether templates are expanded, which is the original's `?? true`.
    #[must_use]
    pub fn expands(&self) -> bool {
        self.expand_prompt_templates.unwrap_or(true)
    }
}

/// Options for a model or thinking-level change, `ModelMutationOptions`.
#[derive(Clone, Copy, Debug, Default)]
pub struct ModelMutationOptions {
    /// Whether to write the new value to the global defaults. Default: session only.
    pub persist: bool,
}

/// What [`AgentSession::cycle_model`] produced, `ModelCycleResult`.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelCycleResult {
    /// The model now selected.
    pub model: Model,
    /// The effective thinking level after the switch.
    pub thinking_level: dpi_ai_core::ModelThinkingLevel,
    /// Whether the cycle moved through `--models` entries or every available model.
    pub is_scoped: bool,
}

/// The direction a cycle moves, which the original spells as two literals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CycleDirection {
    /// Towards the end of the list.
    Forward,
    /// Towards its start.
    Backward,
}

impl CycleDirection {
    /// The wire spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            CycleDirection::Forward => "forward",
            CycleDirection::Backward => "backward",
        }
    }
}

/// The index a cycle moves to, `getNextCycleIndex`.
///
/// `None` when there is nothing to move to: an empty list, or a single entry that is already
/// selected. A current index of `-1` means the selection is not in the list at all, and then forward
/// picks the first entry and backward the last, so a one-entry list still selects its only model.
#[must_use]
pub fn next_cycle_index(
    current_index: i64,
    length: usize,
    direction: CycleDirection,
) -> Option<usize> {
    if length == 0 {
        return None;
    }
    if current_index < 0 {
        return Some(match direction {
            CycleDirection::Forward => 0,
            CycleDirection::Backward => length - 1,
        });
    }
    if length == 1 {
        return None;
    }
    let current = usize::try_from(current_index).ok()? % length;
    Some(match direction {
        CycleDirection::Forward => (current + 1) % length,
        CycleDirection::Backward => (current + length - 1) % length,
    })
}

/// How many tokens the conversation costs against its window, `ContextUsage`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContextUsage {
    /// The estimated token count, or `None` when the figure is unknown.
    pub tokens: Option<f64>,
    /// The window those tokens are measured against.
    pub context_window: f64,
    /// `tokens` as a percentage of the window, or `None` with `tokens`.
    pub percent: Option<f64>,
}

/// Session statistics for `/session`, `SessionStats`.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionStats {
    /// The session's file, when it has one.
    pub session_file: Option<String>,
    /// The session's id.
    pub session_id: String,
    /// How many user messages the session holds, including compacted ones.
    pub user_messages: u64,
    /// How many assistant messages.
    pub assistant_messages: u64,
    /// How many tool calls the assistant messages requested.
    pub tool_calls: u64,
    /// How many tool results.
    pub tool_results: u64,
    /// How many transcript messages in total.
    pub total_messages: u64,
    /// Token totals across every request the session billed.
    pub tokens: TokenTotals,
    /// Total cost, as the provider or the catalogue reported it.
    pub cost: f64,
    /// How much context the conversation occupies now.
    pub context_usage: Option<ContextUsage>,
}

/// A session's token totals, `UsageTotals`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TokenTotals {
    /// Prompt tokens.
    pub input: f64,
    /// Completion tokens.
    pub output: f64,
    /// Prompt tokens served from cache.
    pub cache_read: f64,
    /// Prompt tokens written to cache.
    pub cache_write: f64,
    /// Cost.
    pub cost: f64,
}

impl TokenTotals {
    /// The four token components summed, which is what `/session` shows as `total`.
    #[must_use]
    pub fn total(self) -> f64 {
        self.input + self.output + self.cache_read + self.cache_write
    }

    /// Adds one usage block, `addUsageToTotals`.
    pub fn add(&mut self, usage: &dpi_ai_core::Usage) {
        self.input += usage.input.get();
        self.output += usage.output.get();
        self.cache_read += usage.cache_read.get();
        self.cache_write += usage.cache_write.get();
        self.cost += usage.cost.total.get();
    }
}

/// What tree navigation produced, `navigateTree`'s result.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TreeNavigationResult {
    /// The removed user message's text, which the UI puts back in the editor.
    pub editor_text: Option<String>,
    /// Whether the user or an extension cancelled.
    pub cancelled: bool,
    /// Whether the summarization was aborted instead.
    pub aborted: bool,
    /// The summary entry, when a summary was written.
    pub summary_entry_id: Option<String>,
}

/// Options for [`AgentSession::navigate_tree`].
#[derive(Clone, Debug, Default)]
pub struct TreeNavigationOptions {
    /// Whether to summarize the branch being abandoned.
    pub summarize: bool,
    /// A user's focus for the summary.
    pub custom_instructions: Option<String>,
    /// Whether `custom_instructions` replaces the default instructions entirely.
    pub replace_instructions: bool,
    /// A label to attach to the position navigated to.
    pub label: Option<String>,
}

/// The session's dependencies and policy, `AgentSessionConfig` minus the agent and its hook slot.
///
/// The agent is passed to [`AgentSession::new`] beside this because it is not policy: it is the object
/// the session drives, and its hook slot has to be installed when the agent is built.
pub struct SessionDependencies {
    /// The transcript store.
    pub store: Arc<dyn SessionStore>,
    /// The configuration store.
    pub settings: Arc<dyn SettingsStore>,
    /// Auth and model routing.
    pub models: Arc<dyn ModelCatalog>,
    /// Skills, prompt templates and the configured prompt.
    pub resources: Arc<dyn ResourceProvider>,
    /// Prepares and runs compaction.
    pub compactor: Arc<dyn Compactor>,
    /// Generates a branch summary for tree navigation.
    pub summarizer: Arc<dyn BranchSummarizer>,
    /// The extension runtime, which dispatches events and owns the registered tools.
    ///
    /// A runtime with no extensions is [`crate::core::agent_session::extensions::NoExtensions`].
    pub extensions: Arc<dyn crate::core::agent_session::extensions::ExtensionRuntime>,
    /// The built-in tools this host supplies, with their definitions.
    ///
    /// `core/tools/index.ts` builds them from the working directory and the settings, and each built-in
    /// reaches the TUI's renderers, so the host supplies the set. The session only needs the
    /// definitions: the executable tools, their exposure, and whether they are built-in (a restored
    /// loadout treats a built-in differently from a late-registered extension tool).
    pub builtin_tools: Arc<Vec<crate::core::agent_session::tools::ToolDefinition>>,
    /// Renders the system prompt and its sections, from `core/system-prompt.ts`.
    pub prompt_builder: Arc<dyn SystemPromptBuilder>,
    /// Writes the session out, when the host can.
    pub exporter: Option<Arc<dyn SessionExporter>>,
    /// Produces a bug-report summary, when the host can.
    pub bug_reporter: Option<Arc<dyn BugReporter>>,
    /// Answers whether a theme name exists, for `export_to_html`.
    pub theme_exists: ThemeNameExists,
    /// Keeps the last request's prompt cache warm, when the host runs one.
    pub cache_warmer: Option<Arc<dyn CacheWarmer>>,
    /// The working directory.
    pub cwd: String,
    /// The clock every timestamp is written from.
    pub clock: Arc<dyn dpi_agent::Clock>,
    /// Models `Ctrl+P` cycles through, from `--models`.
    ///
    /// The seed for the session's live cycle list: it is copied at construction, and a later change goes
    /// through `set_scoped_models` rather than this field, so a host must not expect edits here to take
    /// effect.
    pub scoped_models: Vec<ScopedModel>,
    /// The initial active built-in tool names. Default: `read`, `bash`, `edit`, `write`.
    pub initial_active_tool_names: Option<Vec<String>>,
    /// Whether the initial tools come from the `defaultTools` setting.
    pub uses_default_tools: bool,
    /// `+name`/`-name` entries applied on top of `defaultTools`, from `--tools`.
    pub default_tool_modifiers: Vec<String>,
    /// Tools to expose, when restricted. An empty list exposes none.
    pub allowed_tool_names: Option<Vec<String>>,
    /// Tools to hide, by name or pattern.
    pub excluded_tool_names: Option<Vec<String>>,
    /// Where the agent runs, which extensions read.
    pub extension_mode: ExtensionMode,
    /// Why the session started, which `session_start` reports.
    pub session_start_reason: crate::extensions::SessionStartReason,
    /// The previously active session file, for a `resume` or `fork` start.
    pub previous_session_file: Option<String>,
}

impl SessionDependencies {
    #[allow(clippy::too_many_arguments)]
    // The original's function takes the same eight inputs; collapsing them into a struct would be a
    // second design of the caller's contract, not a simplification.
    /// Policy defaults, matching the original's, with the four required dependencies.
    ///
    /// A caller that wants the defaults writes one line per dependency and `..Default::default()`;
    /// the default `cwd` is the store's, which is where the original reads it from when unset.
    #[must_use]
    pub fn new(
        store: Arc<dyn SessionStore>,
        settings: Arc<dyn SettingsStore>,
        models: Arc<dyn ModelCatalog>,
        resources: Arc<dyn ResourceProvider>,
        compactor: Arc<dyn Compactor>,
        summarizer: Arc<dyn BranchSummarizer>,
        extensions: Arc<dyn crate::core::agent_session::extensions::ExtensionRuntime>,
        clock: Arc<dyn dpi_agent::Clock>,
    ) -> Self {
        Self {
            store,
            settings,
            models,
            resources,
            compactor,
            summarizer,
            extensions,
            builtin_tools: Arc::new(Vec::new()),
            prompt_builder: Arc::new(crate::core::agent_session::config::PlainPrompt),
            exporter: None,
            bug_reporter: None,
            theme_exists: Arc::new(|_| false),
            cache_warmer: None,
            cwd: String::new(),
            clock,
            scoped_models: Vec::new(),
            initial_active_tool_names: None,
            uses_default_tools: false,
            default_tool_modifiers: Vec::new(),
            allowed_tool_names: None,
            excluded_tool_names: None,
            extension_mode: ExtensionMode::Print,
            session_start_reason: crate::extensions::SessionStartReason::Startup,
            previous_session_file: None,
        }
    }
}

/// The prompt options the session builds and hands to the system-prompt builder.
///
/// The original's `NormalizedBuildSystemPromptOptions` is that builder's result; `core/system-prompt.ts`
/// needs the docs and examples paths (`config.ts`) and the skill formatter (`core/skills.ts`), and is
/// excluded here. The session still has to *track* the options, because a mid-conversation prompt
/// change is expressed as a diff of its sections, so the parts it can compute are here:
///
///   * `selected_tools`, `hidden_tools`, `tool_snippets`, `tool_guidelines` - the loadout's view;
///   * `custom_prompt`, `append_system_prompt` - the resource loader's;
///   * `sections` - the diff, which is the one thing the session sends to the model.
///
/// The rendering itself (base prompt text, skills header, cwd block) is
/// [`crate::core::agent_session::system_prompt::SystemPromptBuilder`]'s, so a host that has the prompt
/// module supplies it and the session does not guess.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PromptOptionsState {
    /// Tools the prompt lists.
    pub selected_tools: Vec<String>,
    /// Selected tools whose declarations requests leave out.
    pub hidden_tools: Vec<String>,
    /// One-line tool snippets by tool name.
    pub tool_snippets: Vec<(String, String)>,
    /// Guideline bullets by tool name.
    pub tool_guidelines: Vec<(String, Vec<String>)>,
    /// The user's replacement for the base prompt, when they configured one.
    pub custom_prompt: Option<String>,
    /// Blocks appended to the prompt.
    pub append_system_prompt: String,
    /// The exact text a `before_agent_start` handler forced, when it did.
    pub force_system_prompt: Option<String>,
    /// Prompt sections, in insertion order, as the diff produced them.
    pub sections: Vec<(String, String)>,
}

impl PromptOptionsState {
    /// The snippet for one tool.
    #[must_use]
    pub fn snippet(&self, name: &str) -> Option<&str> {
        self.tool_snippets
            .iter()
            .find(|(tool, _)| tool == name)
            .map(|(_, snippet)| snippet.as_str())
    }

    /// The guidelines for one tool.
    #[must_use]
    pub fn guidelines(&self, name: &str) -> &[String] {
        self.tool_guidelines
            .iter()
            .find(|(tool, _)| tool == name)
            .map(|(_, guidelines)| guidelines.as_slice())
            .unwrap_or_default()
    }
}

/// The prompt content the session reads from its resource loader, gathered once per rebuild.
///
/// A struct because the four reads happen together and a caller building a prompt needs all of them;
/// reading them separately would let a reload change one between two reads of the same prompt.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResourceSnapshot {
    /// The user's prompt, when configured.
    pub system_prompt: Option<String>,
    /// Appended blocks.
    pub append_system_prompt: String,
    /// The loaded skills.
    pub skills: Vec<Skill>,
    /// The loaded context files.
    pub context_files: Vec<ContextFile>,
}

/// Builds the rendered system prompt from the tracked options.
///
/// The session owns the *diff* of the prompt's sections (what a mid-conversation change sends), but
/// the rendering belongs to `core/system-prompt.ts`, which is ported separately because it reads the
/// package's docs and examples paths. So the session takes a builder: an object that answers the two
/// questions the session asks - "this prompt's sections" and "this prompt's text".
pub trait SystemPromptBuilder: Send + Sync {
    /// The prompt's named sections, for diffing against what the model last saw.
    fn sections(
        &self,
        options: &PromptOptionsState,
        resources: &ResourceSnapshot,
    ) -> Vec<(String, String)>;

    /// The rendered prompt text.
    fn render(&self, options: &PromptOptionsState, resources: &ResourceSnapshot) -> String;
}

/// A prompt builder that renders the configured prompt and the append blocks, and nothing else.
///
/// `core/system-prompt.ts`'s rendering is the package's base prompt text plus a skills header, a
/// context-file section and a cwd block, and it is excluded from this crate because it reads the
/// package's installed paths. This builder is what a host with no prompt module gets: the user's custom
/// prompt and the appended blocks, joined the way the original joins them. It is *not* a stand-in for
/// the real builder - a session created with it sends a prompt missing the built-in instructions, which
/// is visible in the first request - so it is the documented deviation rather than a silent default.
pub struct PlainPrompt;

impl SystemPromptBuilder for PlainPrompt {
    fn sections(
        &self,
        options: &PromptOptionsState,
        _resources: &ResourceSnapshot,
    ) -> Vec<(String, String)> {
        let mut sections = Vec::new();
        if let Some(prompt) = &options.custom_prompt {
            sections.push(("custom".to_owned(), prompt.clone()));
        }
        if !options.append_system_prompt.is_empty() {
            sections.push(("append".to_owned(), options.append_system_prompt.clone()));
        }
        sections
    }

    fn render(&self, options: &PromptOptionsState, _resources: &ResourceSnapshot) -> String {
        if let Some(forced) = &options.force_system_prompt {
            return forced.clone();
        }
        let mut parts: Vec<String> = Vec::new();
        if let Some(prompt) = &options.custom_prompt {
            parts.push(prompt.clone());
        }
        if !options.append_system_prompt.is_empty() {
            parts.push(options.append_system_prompt.clone());
        }
        for (_, value) in &options.sections {
            parts.push(value.clone());
        }
        parts.join("\n\n")
    }
}
