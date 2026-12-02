// The session layer: what the interactive mode, print mode and the RPC server all drive.
//
// `core/agent-session.ts` is 4,579 lines and one class, because TypeScript lets a class grow without
// anybody noticing. It is not one concept. This module splits it by what a reader needs to know:
//
// | File | Original | Concept |
// | --- | --- | --- |
// | [`agent_session`] | the class, its config, its read-only surface | the handle, model and thinking selection, the tool registry, disposal |
// | [`turns`] | `_startRun`, `_handlePostAgentRun`, `_checkCompaction`, `_prepareRetry`, the installed hooks | the turn loop and the two boundaries |
// | [`prompt`] | `prompt`, `steer`, `followUp`, `sendCustomMessage`, `sendUserMessage`, the queues, bash | prompt intake |
// | [`compaction`] | `_checkCompaction`'s decision, `estimateProjectedContextTokens`, `shouldCompact` | when to compact, as a pure decision |
// | [`maintenance`] | `compact`, `_runAutoCompaction`, `_omitRecoveryAttempt`, boundary drafts | running a compaction and applying a boundary |
// | [`navigation`] | `navigateTree` | moving the tree's leaf |
// | [`checkpoints`] | `collectEntriesForBranchSummary`, `_buildBoundaryContext` | what a navigation or a boundary leaves behind |
// | [`model_selection`] | `setModel`, `cycleModel`, `setThinkingLevel`, the branch records | what was selected and when to record it |
// | [`tools`] | `_refreshToolRegistry`, `_applyToolLoadout`, `_isAllowedTool`, `_getCallableTools` | registered vs. active vs. callable |
// | [`retry`] | `_isRetryableError`, `_prepareRetry`'s policy | which failures to repeat |
// | [`stats`] | `getSessionStats`, `getContextUsage`, `getLastAssistantText` | the numbers |
// | [`events`] | `AgentSessionEvent` | what the session publishes |
// | [`state`] | the class's forty fields | the phase, the queues, the handles |
// | [`hooks`] | the six assigned hook properties | the hooks, and the slot that breaks the cycle |
// | [`seams`] | the five classes it is constructed with | what the session needs from its surroundings |
// | [`extensions`] | `ExtensionRunner`'s surface | what the session asks an extension runtime |
// | [`config`] | `AgentSessionConfig` and its option types | construction |
// | [`skill`] | `parseSkillBlock`, `_expandSkillCommand`'s format | the skill-block grammar |
//
// Three of the seams - [`seams::SessionStore`], [`seams::SettingsStore`] and [`seams::ModelCatalog`] - stand
// for modules being ported in the same batch. Each trait states exactly the members this layer calls, so the
// real types implement them without this module changing. No stand-in silently answers "nothing": a session
// constructed without a store cannot be constructed at all, because the store is a required constructor
// argument.
//
// ## The one thing that is not here
//
// Rendering. `core/agent-session.ts` reaches the TUI exactly once, to validate a theme name in
// `exportToHtml`, and that is a [`seams::ThemeNameExists`] function here. Everything else a mode draws is
// built from the event stream.

// `agent_session/agent_session.rs` mirrors `core/agent-session.ts`'s primary module, so the
// module names its own parent - the original's shape, kept for the same reason.
#[allow(clippy::module_inception)]
pub mod abort_stream;
// The file is the module the directory is named for, which is the original's layout
// (`core/agent-session/agent-session.ts`) and what every path in this crate spells.
#[allow(clippy::module_inception)]
pub mod agent_session;
pub mod checkpoints;
pub mod compaction;
pub mod compactor;
pub mod config;
pub mod events;
pub mod events_handling;
pub mod extensions;
pub mod hooks;
pub mod maintenance;
pub mod model_selection;
pub mod navigation;
pub mod prompt;
pub mod replies;
pub mod retry;
pub mod seams;
pub mod skill;
pub mod start;
pub mod state;
pub mod stats;
pub mod tools;
pub mod turns;

pub use agent_session::{AgentSession, SessionCore, SessionHost, Subscription};
pub use checkpoints::{BoundaryKind, LeafMove, build_preview, leaf_move};
pub use compaction::{CompactionCase, ProjectedEstimate, estimate_projected, plan};
pub use compactor::ModelCompactor;
pub use config::{
    CompactionReason, CycleDirection, ModelCycleResult, ModelMutationOptions, PromptDisposition,
    PromptOptions, QueuedInputDisposition, RunTrigger, SessionDependencies, SessionStats,
    StreamingBehavior, TokenTotals, TreeNavigationOptions, TreeNavigationResult,
};
pub use events::{AgentEndEvent, AgentSessionEvent, CompactionResult, SummarizationSource};
pub use extensions::{BoundaryResult, ExtensionRuntime, NoExtensions, SessionBoundaryDraft};
pub use model_selection::{
    available_levels, clamp_level, level_for_model_switch, next_model, next_thinking_level,
    supports_thinking,
};
pub use seams::{
    BranchSummarizer, CacheWarmer, CompactionPreparation, CompactionSettings, Compactor,
    ContextFile, ModelCatalog, ModelRoute, ModelRouteReason, ModelRouteRequest, ResolvedAuth,
    ResourceProvider, RetrySettings, ScopedModel, SessionEntry, SessionExporter, SessionProjection,
    SessionStore, SettingsStore, Skill, SummarizationAuth, ThemeNameExists,
};
pub use skill::{ParsedSkillBlock, build_skill_block, parse_skill_block};
pub use state::{Activity, Delivery, Maintenance, SessionState, SharedState};
pub use tools::{ToolDefinition, ToolExposure, ToolInfo, ToolRegistry, ToolSource};

/// Why a session operation was refused.
///
/// A typed error rather than a `String`: a mode has to tell "the model has no auth" from "wait for the
/// response to finish" to choose what to tell the user, and matching on a message would be a bug farm.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionError {
    /// No model is selected.
    NoModelSelected,
    /// The provider has no credentials.
    NoAuth {
        /// The provider.
        provider: String,
        /// The message a user reads.
        message: String,
    },
    /// A prompt arrived while the agent was running and named no streaming behaviour.
    StreamingWithoutBehavior,
    /// A prompt arrived while a compaction was in progress.
    Compacting,
    /// A run, a prompt preflight or a compaction blocks the operation.
    Busy {
        /// The message a user reads.
        message: String,
    },
    /// Tree navigation's target entry does not exist.
    EntryNotFound {
        /// The requested id.
        id: String,
    },
    /// There is nothing a compaction could replace.
    NothingToCompact {
        /// Why, as a user reads it.
        reason: String,
    },
    /// The compaction or summarization failed.
    CompactionFailed {
        /// The message a user reads.
        message: String,
    },
    /// Summarization needs a model and none is selected.
    NoModelForSummarization,
    /// An extension command cannot be queued.
    CannotQueueCommand {
        /// The command's name.
        command: String,
    },
    /// Exporting is unavailable because the host installed no writer.
    ExportUnavailable,
    /// The host refused an export.
    ExportFailed {
        /// Why.
        message: String,
    },
    /// A model-runtime operation failed.
    ModelRuntime {
        /// The provider.
        provider: String,
        /// Why.
        message: String,
    },
    /// A reload was refused while the session was busy.
    ReloadWhileBusy {
        /// The message a user reads.
        message: String,
    },
    /// The transcript store could not answer something the operation required.
    Store {
        /// Why.
        message: String,
    },
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionError::NoModelSelected => {
                formatter.write_str("No model selected. Use /model or configure a default model.")
            }
            SessionError::NoAuth { message, .. } | SessionError::Busy { message } => {
                formatter.write_str(message)
            }
            SessionError::StreamingWithoutBehavior => formatter.write_str(
                "Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message.",
            ),
            SessionError::Compacting => formatter.write_str(
                "Cannot submit a prompt while compaction is in progress. Wait for compaction to finish and retry.",
            ),
            SessionError::EntryNotFound { id } => write!(formatter, "Entry {id} not found"),
            SessionError::NothingToCompact { reason } => formatter.write_str(reason),
            SessionError::CompactionFailed { message } => formatter.write_str(message),
            SessionError::NoModelForSummarization => {
                formatter.write_str("No model available for summarization")
            }
            SessionError::CannotQueueCommand { command } => write!(
                formatter,
                "Extension command \"/{command}\" cannot be queued. Use prompt() or execute the command when not streaming."
            ),
            SessionError::ExportUnavailable => {
                formatter.write_str("Exporting is unavailable: this session has no writer installed")
            }
            SessionError::ExportFailed { message } => formatter.write_str(message),
            SessionError::ModelRuntime { provider, message } => {
                write!(formatter, "{provider}: {message}")
            }
            SessionError::ReloadWhileBusy { message } => formatter.write_str(message),
            SessionError::Store { message } => formatter.write_str(message),
        }
    }
}

impl std::error::Error for SessionError {}
