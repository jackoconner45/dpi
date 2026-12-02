// What a session needs from its surroundings, stated as traits because those modules are being
// ported beside this one.
//
// `core/agent-session.ts` imports five things it does not own: `SessionManager` (the transcript
// store), `SettingsManager` (configuration), `ResourceLoader` (skills, prompts, themes, extensions),
// `ModelRuntime` (auth and model routing) and, for one theme check in `exportToHtml`, the theme
// registry. Each is a concrete class in the original, constructed by whoever creates the session.
//
// Three of those five are being ported concurrently in this same batch (`core/session-manager.ts`,
// `core/settings-manager.ts`, `core/model-runtime.ts`), so this module defines the members agent-session
// actually calls and nothing else. A trait is the seam: the port of `SessionManager` implements
// [`SessionStore`] once it lands, and this module does not have to change. Defining a struct that
// silently answered `None` to everything would be the one failure this port has refused: a session
// that compiles against behaviour which does not exist.
//
// ## Why the entry view is its own enum
//
// The store's real entry type (`session-manager.ts`'s `SessionEntry`) is an eleven-member union whose
// members carry file-format detail the session never reads: `parentId` for the tree walk, `usage`
// entries' categories, label targets. What the session reads is which entries exist, in what order,
// and five payloads: a message, a compaction's summary and timestamp, a `thinking_level_change`'s
// level, a `model_change`'s provider and id, and a `context_edit`'s target. [`SessionEntry`] is that
// view. A store whose entry has a kind this enum does not model reports
// [`SessionEntry::Other`] with the kind's name, because a session file written by a newer dpi is a
// trust boundary: it may carry an entry this port does not know, and dropping the entry silently
// would hide it from the branch walk that decides what a compaction keeps.
//
// ## Cost
//
// `branch()` and `entries()` return owned vectors of owned entries. `SessionManager` in the original
// returns "read methods" that are defensive copies for the same reason: a caller that mutated the
// live array would corrupt the tree. The copies are per-turn, not per-event.

use std::sync::Arc;

use dpi_agent::AgentMessage;
use dpi_ai_core::{JsonValue, Model, ModelThinkingLevel, Usage};

use crate::core::source_info::SourceInfo;
use crate::messages::MessageContent;

/// How many tokens a compaction may leave unused, per model.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompactionSettings {
    /// Whether compaction may run at all.
    pub enabled: bool,
    /// Tokens kept free for the next response.
    pub reserve_tokens: f64,
    /// Tokens of recent history a compaction keeps verbatim.
    pub keep_recent_tokens: f64,
}

/// The retry policy, `settings.retry`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RetrySettings {
    /// Whether retrying is enabled.
    pub enabled: bool,
    /// How many attempts after the first.
    pub max_retries: u32,
    /// The first backoff.
    pub base_delay_ms: f64,
    /// The largest backoff the agent turn will wait.
    pub max_agent_delay_ms: f64,
}

impl RetrySettings {
    /// The backoff before attempt `attempt` (one-based), `retryDelayMs`.
    ///
    /// Doubles per attempt and is capped. A non-safe integer becomes the maximum, as the original's
    /// `Number.isSafeInteger` guard does, so an absurd attempt count still sleeps a finite time.
    #[must_use]
    pub fn delay_ms(&self, attempt: u32) -> f64 {
        let exponent = i32::try_from(attempt.saturating_sub(1)).unwrap_or(i32::MAX);
        let delay = self.base_delay_ms * 2f64.powi(exponent.min(1023));
        if !delay.is_finite() {
            return self.max_agent_delay_ms;
        }
        delay.min(self.max_agent_delay_ms)
    }
}

/// Branch-summary settings, `settings.branchSummary`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BranchSummarySettings {
    /// Tokens kept free so the summary request fits the model's window.
    pub reserve_tokens: f64,
    /// Whether tree navigation skips the "summarize?" question.
    pub skip_prompt: bool,
}

/// A model plus the thinking level the user chose for it, a `--models` entry.
#[derive(Clone, Debug, PartialEq)]
pub struct ScopedModel {
    /// The model.
    pub model: Model,
    /// The level this entry asks for, when it asked for one.
    pub thinking_level: Option<ModelThinkingLevel>,
}

#[allow(clippy::large_enum_variant)]
// The variants differ in size because they mirror distinct original records; a transcript entry is
// built and walked, never swapped in place, so boxing would cost an allocation per field access.
/// One entry of a session branch, as the session reads it.
///
/// See the module docs for why this is a view rather than the store's own type.
#[derive(Clone, Debug, PartialEq)]
pub enum SessionEntry {
    /// A transcript message.
    Message {
        /// The entry's id, which a context edit or a boundary draft names.
        id: String,
        /// The message.
        message: AgentMessage,
    },
    /// A compaction boundary.
    Compaction {
        /// The entry's id.
        id: String,
        /// When it was written, in milliseconds since the epoch.
        ///
        /// A comparison against an assistant message's timestamp decides whether a stale usage
        /// figure predates the boundary, which is why the session reads it.
        timestamp_ms: f64,
        /// The summary that replaced the history.
        summary: String,
        /// How many tokens the history held before it was compacted.
        ///
        /// The summary card prints it, which is the only reader.
        tokens_before: i64,
        /// Usage from the model call that generated the summary, when it reported one.
        ///
        /// The cost breakdown attributes it to `Tools/summaries`, which is why the session reads it.
        usage: Option<dpi_ai_core::Usage>,
    },
    /// The thinking level was changed.
    ThinkingLevelChange {
        /// The entry's id.
        id: String,
        /// The level that was recorded.
        level: ModelThinkingLevel,
    },
    /// The model was changed.
    ModelChange {
        /// The entry's id.
        id: String,
        /// The provider that was recorded.
        provider: String,
        /// The model id that was recorded.
        model_id: String,
    },
    /// An earlier entry's contribution to model context was replaced or omitted.
    ContextEdit {
        /// The entry's id.
        id: String,
        /// The entry being edited.
        target_id: String,
        /// `Some` replaces its content, `None` omits it from model context.
        replacement: Option<JsonValue>,
    },
    /// A branch summary written by tree navigation.
    BranchSummary {
        /// The entry's id.
        id: String,
        /// The summary text.
        summary: String,
        /// When it was written, in milliseconds since the epoch.
        timestamp_ms: f64,
        /// Usage from the model call that generated the summary, when it reported one.
        usage: Option<dpi_ai_core::Usage>,
    },
    /// Usage a cache warmer or an extension recorded.
    Usage {
        /// The entry's id.
        id: String,
        /// The provider the usage was attributed to.
        provider: String,
        /// The model id the usage was attributed to.
        model: String,
        /// The usage block.
        usage: Usage,
    },
    /// An entry this module does not read, named so a diagnostic can report it.
    ///
    /// A newer dpi writing an entry kind this port does not model is a decided trust boundary; the
    /// entry is reported rather than dropped, so a branch walk can say it skipped something.
    Other {
        /// The entry's id.
        id: String,
        /// The entry's kind, as the file spells it.
        kind: String,
    },
}

impl SessionEntry {
    /// The entry's id.
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            SessionEntry::Message { id, .. }
            | SessionEntry::Compaction { id, .. }
            | SessionEntry::ThinkingLevelChange { id, .. }
            | SessionEntry::ModelChange { id, .. }
            | SessionEntry::ContextEdit { id, .. }
            | SessionEntry::BranchSummary { id, .. }
            | SessionEntry::Usage { id, .. }
            | SessionEntry::Other { id, .. } => id,
        }
    }

    /// The checkable kind, which is the original's `type` member.
    #[must_use]
    pub fn kind(&self) -> &str {
        match self {
            SessionEntry::Message { .. } => "message",
            SessionEntry::Compaction { .. } => "compaction",
            SessionEntry::ThinkingLevelChange { .. } => "thinking_level_change",
            SessionEntry::ModelChange { .. } => "model_change",
            SessionEntry::ContextEdit { .. } => "context_edit",
            SessionEntry::BranchSummary { .. } => "branch_summary",
            SessionEntry::Usage { .. } => "usage",
            SessionEntry::Other { kind, .. } => kind,
        }
    }
}

/// One source entry's contribution to model context.
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectedEntry {
    /// The entry the messages came from. A context edit replaces a message's content but the
    /// projection still attributes it to the entry that was edited, which is what lets the session
    /// map a projected message back to a persisted entry.
    pub source_entry_id: String,
    /// The messages this entry contributes, after context edits and compaction.
    pub messages: Vec<AgentMessage>,
}

/// The conversation a request is built from, `SessionProjection`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionProjection {
    /// Every message the request will carry, in order.
    pub messages: Vec<AgentMessage>,
    /// The same messages grouped by the entry they came from.
    pub entries: Vec<ProjectedEntry>,
}

/// The transcript store: `SessionManager`, as agent-session uses it.
///
/// Every method takes `&self`, because the original's manager is shared by the agent, the session and
/// the extensions that append custom entries, and Rust's `&mut` would force a caller to prove
/// exclusive access a session never has. An implementation owns its own interior mutability.
pub trait SessionStore: Send + Sync {
    /// The session's id.
    fn session_id(&self) -> String;

    /// The session's file, or `None` when the session is in memory.
    fn session_file(&self) -> Option<String>;

    /// The session's display name.
    fn session_name(&self) -> Option<String>;

    /// The working directory the session was created in.
    ///
    /// Returns an owned string because the store may be mutated concurrently; the session copies it
    /// once per call rather than holding a borrow across an await.
    fn cwd(&self) -> String;

    /// The entries from the root to the current leaf, inclusive.
    fn branch(&self) -> Vec<SessionEntry>;

    /// The same branch in the store's own shape, root first.
    ///
    /// [`SessionEntry`] is the session's view: the payloads the session reads and nothing else. A
    /// compaction needs the store's record, because `prepareCompaction` reads what the view drops - a
    /// boundary's `firstKeptEntryId` is where a projection truncates, its `details` and `fromHook`
    /// carry the file tracking a later summary continues, and parent links are what a path walk
    /// follows. Asking the store for its own entries is what `prepareCompaction(this.sessionManager
    /// .getBranch(), …)` does in the original; reconstructing them from the view would be a second,
    /// lossier transcript.
    fn branch_entries(&self) -> Vec<crate::session_manager::SessionEntry>;

    /// Every entry in the file in the store's own shape, including branches the leaf is not on.
    ///
    /// An extension reads the transcript through `ctx.sessionManager.getEntries()`, which the
    /// original answers with the manager's whole entry list - the file's records, parent links
    /// included. The session view above drops those, so this is the same question asked of the
    /// store itself. A store that keeps only its branch answers the branch: both are a real
    /// transcript, and answering the narrower one never invents an entry.
    fn file_entries(&self) -> Vec<crate::session_manager::SessionEntry> {
        self.branch_entries()
    }

    /// Every entry in the file, including branches the leaf is not on.
    fn entries(&self) -> Vec<SessionEntry>;

    /// One entry by id.
    fn entry(&self, id: &str) -> Option<SessionEntry>;

    /// The parent of an entry, or `None` when it is the root or unknown.
    ///
    /// The entry view carries no `parent_id` because nothing else in the session reads it; tree
    /// navigation is the one caller, and a store that cannot answer returns `None` and the navigation
    /// treats the target as unrelated to the leaf (a conservative over-summary rather than an
    /// under-summary).
    fn parent_of(&self, _id: &str) -> Option<String> {
        None
    }

    /// The text of a `custom_message` entry, for the editor after navigating to one.
    fn custom_message_text(&self, _id: &str) -> Option<String> {
        None
    }

    /// The current leaf, or `None` for an empty tree.
    fn leaf_id(&self) -> Option<String>;

    /// The conversation a request is built from.
    fn projection(&self) -> SessionProjection;

    /// Appends a transcript message; returns the new entry's id.
    fn append_message(&self, message: AgentMessage) -> String;

    /// Appends an extension-injected message; returns the new entry's id.
    fn append_custom_message(
        &self,
        custom_type: &str,
        content: MessageContent,
        display: bool,
        details: Option<JsonValue>,
    ) -> String;

    /// Appends an extension's own data entry, which reaches no request.
    fn append_custom_entry(&self, custom_type: &str, data: Option<JsonValue>) -> String;

    /// Appends a context edit: `None` omits the target, `Some` replaces its content.
    fn append_context_edit(&self, target_id: &str, replacement: Option<JsonValue>) -> String;

    /// Appends a compaction boundary.
    fn append_compaction(
        &self,
        summary: &str,
        first_kept_entry_id: &str,
        tokens_before: f64,
        details: Option<JsonValue>,
        from_extension: bool,
        usage: Option<Usage>,
    ) -> String;

    /// Records attributed usage and answers the entry it wrote, `appendUsage`.
    ///
    /// The cache warmer writes one per refresh; the answer carries the entry's id (which `onWarmed`
    /// names) and the dollars it was billed. A store that does not record usage entries answers an
    /// empty entry, and the warmer then reports a zero cost rather than inventing one.
    fn append_usage(
        &self,
        _kind: &str,
        _provider: &str,
        _model: &str,
        usage: &dpi_ai_core::Usage,
        _note: Option<&str>,
    ) -> crate::core::cache_warmer::WarmUsageEntry {
        crate::core::cache_warmer::WarmUsageEntry {
            id: String::new(),
            total_cost: usage.cost.total.get(),
            note: None,
        }
    }

    /// Records a model change on the branch.
    fn append_model_change(&self, provider: &str, model_id: &str) -> String;

    /// Records a thinking-level change on the branch.
    fn append_thinking_level_change(&self, level: ModelThinkingLevel) -> String;

    /// Records the session's display name.
    fn append_session_info(&self, name: &str) -> String;

    /// Attaches a label to an entry.
    fn append_label_change(&self, entry_id: &str, label: &str) -> String;

    /// Writes a branch summary at `new_leaf` and moves the leaf there.
    fn branch_with_summary(
        &self,
        new_leaf: Option<&str>,
        summary: &str,
        details: Option<JsonValue>,
        from_extension: bool,
        usage: Option<Usage>,
    ) -> String;

    /// Moves the leaf to an existing entry.
    fn branch_to(&self, entry_id: &str);

    /// Moves the leaf to the root.
    fn reset_leaf(&self);

    /// A private copy of the branch, for previewing what a boundary's drafts would produce.
    ///
    /// The original builds an in-memory manager seeded with the header and the branch. A store that
    /// cannot fork answers `None`, and the session treats the preview as unavailable rather than
    /// guessing, because a boundary handler's `canContinue` is what decides whether a run continues.
    fn fork_for_preview(&self) -> Option<Box<dyn SessionStore>>;
}

/// The configuration store: `SettingsManager`, as agent-session uses it.
///
/// Thirty-one getters and nine setters in the original; these are the ones a session reads. A
/// settings value is read at the moment it is needed rather than cached, which is what makes a
/// `reload()` visible to the next turn without restarting anything.
pub trait SettingsStore: Send + Sync {
    /// Whether the project in `cwd` is trusted.
    fn is_project_trusted(&self) -> bool;
    /// Whether tool-produced images are resized automatically.
    fn image_auto_resize(&self) -> bool;
    /// The prefix prepended to every bash command, such as `shopt -s expand_aliases`.
    fn shell_command_prefix(&self) -> String;
    /// The shell to run bash commands with, when the user chose one.
    fn shell_path(&self) -> Option<String>;
    /// The compaction policy for a model, or the global one.
    fn compaction_settings(&self, model: Option<&Model>) -> CompactionSettings;
    /// The branch-summary policy.
    fn branch_summary_settings(&self) -> BranchSummarySettings;
    /// The retry policy.
    fn retry_settings(&self) -> RetrySettings;
    /// Whether compaction is enabled.
    fn compaction_enabled(&self) -> bool;

    /// `getCacheWarmingMode`: what the settings file says, defaulting to `idle`.
    ///
    /// A seam that does not track the setting answers the default, which is what
    /// `CacheWarmingMode::from_setting(None)` gives.
    fn cache_warming_mode(&self) -> crate::core::cache_warmer::CacheWarmingMode {
        crate::core::cache_warmer::CacheWarmingMode::Idle
    }
    /// Enables or disables compaction.
    fn set_compaction_enabled(&self, enabled: bool) -> bool;
    /// Whether retrying is enabled.
    fn retry_enabled(&self) -> bool;
    /// Enables or disables retrying.
    fn set_retry_enabled(&self, enabled: bool) -> bool;
    /// How queued steering messages are delivered.
    fn steering_mode(&self) -> dpi_agent::QueueMode;
    /// Sets the steering mode.
    fn set_steering_mode(&self, mode: dpi_agent::QueueMode) -> bool;
    /// How queued follow-up messages are delivered.
    fn follow_up_mode(&self) -> dpi_agent::QueueMode;
    /// Sets the follow-up mode.
    fn set_follow_up_mode(&self, mode: dpi_agent::QueueMode) -> bool;
    /// The thinking level recorded for one model, when the user set one.
    fn model_thinking_level(&self, provider: &str, model_id: &str) -> Option<ModelThinkingLevel>;
    /// The default thinking level, when the user set one.
    fn default_thinking_level(&self) -> Option<ModelThinkingLevel>;
    /// Records the default thinking level.
    fn set_default_thinking_level(&self, level: ModelThinkingLevel) -> bool;
    /// Records the default model and provider.
    fn set_default_model_and_provider(&self, provider: &str, model_id: &str) -> bool;
    /// The model patterns the selector is restricted to, when it is.
    fn enabled_models(&self) -> Option<Vec<String>>;
    /// Records the enabled-model patterns.
    fn set_enabled_models(&self, patterns: Vec<String>) -> bool;
    /// The `defaultTools` setting, when it is set.
    fn default_tools(&self) -> Option<Vec<String>>;
    /// The theme the user chose.
    fn theme(&self) -> Option<String>;
    /// Records the theme the user chose, `settingsManager.setTheme(themeName)`.
    ///
    /// `ctx.ui.setTheme(name)` reaches this after the theme has been applied, which is the original's
    /// order: a successful switch persists, a failed one does not. A store that cannot write answers
    /// `false` - the theme still applies for the rest of the run, it just is not remembered.
    fn set_theme(&self, _theme_name: &str) -> bool {
        false
    }
    /// Re-reads the settings files, so a `reload()` sees what changed on disk.
    ///
    /// Returns whether the reload succeeded; a failed reload is reported rather than thrown, because
    /// the session must stay usable with the settings it has.
    fn reload(&self) -> Result<(), String>;
}

/// What the session needs from `ModelRuntime`.
///
/// A trait rather than the concrete type because `core/model-runtime.ts` is being ported beside this
/// module. Four of these answers are synchronous in the original (`getModel`, `getPhysicalModel`,
/// `hasConfiguredAuth`, `isUsingOAuth`) and three are async (`getAuth`, `checkAuth`,
/// `resolveModel`), which the trait keeps.
#[async_trait::async_trait]
pub trait ModelCatalog: Send + Sync {
    /// A model by provider and id, including virtual models.
    fn get_model(&self, provider: &str, model_id: &str) -> Option<Model>;

    /// The physical model behind a provider/model pair, which is what a virtual model's responses
    /// name and what its limits come from.
    fn get_physical_model(&self, provider: &str, model_id: &str) -> Option<Model>;

    /// Every model the user can select right now.
    fn available_models(&self) -> Vec<Model>;

    /// Whether stored credentials for `provider` exist without asking the network.
    fn has_configured_auth(&self, provider: &str) -> bool;

    /// Whether `provider` authenticates through OAuth, which decides the failure a user is told about.
    fn is_using_oauth(&self, provider: &str) -> bool;

    /// Whether `provider`'s OAuth credential is a subscription, which the footer marks `(sub)`.
    ///
    /// `isUsingSubscription`: OAuth *and* the provider declares `auth.oauth.isSubscription`. A host
    /// that cannot tell answers `false`, which draws the cost without the marker - the footer's
    /// pre-subscription shape.
    fn is_using_subscription(&self, _provider: &str) -> bool {
        false
    }

    /// Resolves a provider's auth for one request.
    async fn auth(&self, model: &Model) -> Result<ResolvedAuth, String>;

    /// Checks whether `provider` can authenticate, which may consult the network.
    async fn check_auth(&self, provider: &str) -> bool;

    /// Routes a virtual model's request to a physical model.
    ///
    /// Returns the model and level the request should use, plus any new router state to record. A
    /// physical model answers itself unchanged, which is what makes the identity case cheap.
    async fn resolve_model(
        &self,
        request: ModelRouteRequest,
        signal: &dpi_ai_core::CancelToken,
    ) -> Result<ModelRoute, String>;

    /// Whether `model` is a virtual entry that a request must be routed through.
    fn is_virtual(&self, model: &Model) -> bool;
}

/// A resolved request auth, `AuthResult`.
///
/// The three credential members are what a request carries; `model` is absent because the caller
/// applies `base_url` itself, and keeping it out of the struct means one place decides the override.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResolvedAuth {
    /// The API key, when the provider takes one.
    pub api_key: Option<String>,
    /// Extra headers. A `None` value is a header that must be *deleted*, which is how the original
    /// spells a removal in its tri-state `ProviderHeaders`.
    pub headers: Option<Vec<(String, Option<String>)>>,
    /// A base URL that overrides the model's.
    pub base_url: Option<String>,
    /// Environment variables the request needs, such as a region.
    pub env: Option<Vec<(String, String)>>,
}

impl ResolvedAuth {
    /// Whether the auth carries no credential at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.api_key.is_none() && self.headers.as_ref().is_none_or(Vec::is_empty)
    }

    /// The headers with deleted ones removed, which is what a request sends.
    #[must_use]
    pub fn live_headers(&self) -> Vec<(String, String)> {
        self.headers
            .iter()
            .flatten()
            .filter_map(|(name, value)| value.clone().map(|value| (name.clone(), value)))
            .collect()
    }
}

/// Why a virtual model's request is being routed, the original's `ModelRouteReason`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelRouteReason {
    /// The first request after a message the user wrote.
    User,
    /// Any other request in the loop, such as after a tool result.
    Continuation,
    /// A retry after a failure.
    Retry,
    /// A request outside the loop, such as a compaction summary.
    Direct,
}

impl ModelRouteReason {
    /// The wire spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ModelRouteReason::User => "user",
            ModelRouteReason::Continuation => "continuation",
            ModelRouteReason::Retry => "retry",
            ModelRouteReason::Direct => "direct",
        }
    }
}

/// One routing request, `ModelRouteRequest`.
#[derive(Clone, Debug)]
pub struct ModelRouteRequest {
    /// The virtual model the user selected.
    pub model: Model,
    /// The level the user selected; its meaning is the router's.
    pub thinking_level: ModelThinkingLevel,
    /// Why the request is being routed.
    pub reason: ModelRouteReason,
    /// The model and level of the latest successful response, so a router can stay on it.
    pub previous: Option<(Model, Option<ModelThinkingLevel>)>,
    /// For a retry: the failed response, which the context no longer contains.
    pub failed: Option<Model>,
    /// The router state recorded on this branch, before this request.
    pub state: Option<JsonValue>,
    /// The conversation the request will carry, as the router sees it.
    pub messages: Vec<dpi_ai_core::Message>,
}

/// Where a routed request goes, `ModelRoute`.
#[derive(Clone, Debug)]
pub struct ModelRoute {
    /// The physical model.
    pub model: Model,
    /// The level the physical model runs at.
    pub thinking_level: ModelThinkingLevel,
    /// New router state to record, when the router advanced it.
    pub state: Option<JsonValue>,
}

/// A summarization request's auth, `SummarizationRequestAuth`.
///
/// The thinking level travels with it because a summary's output size is derived from the model it
/// is made against, and a routed model may run at a different level than the selection.
#[derive(Clone, Debug)]
pub struct SummarizationAuth {
    /// The model to summarize with.
    pub model: Model,
    /// The API key, when the provider takes one.
    pub api_key: Option<String>,
    /// Extra headers.
    pub headers: Option<Vec<(String, String)>>,
    /// Environment variables.
    pub env: Option<Vec<(String, String)>>,
    /// The level the summary request runs at.
    pub thinking_level: ModelThinkingLevel,
}

/// Prepares and runs one compaction, `prepareCompaction` plus `compact`.
///
/// The preparation is the ported one (`core/compaction/compaction.rs`); the model call it feeds is
/// the host's, because the transport is the host's (a print run, an interactive session and the RPC
/// server each install their own). A host that has no model to summarize with has no business
/// installing a compactor, which is why this trait has no "unavailable" answer.
#[async_trait::async_trait]
pub trait Compactor: Send + Sync {
    /// What a compaction would replace, or `None` when there is nothing to compact.
    ///
    /// Over the store the compactor was built with, which is the original's
    /// `prepareCompaction(this.sessionManager.getBranch(), settings)`.
    fn prepare(&self, settings: CompactionSettings) -> Option<CompactionPreparation>;

    /// Summarizes a prepared compaction.
    ///
    /// `custom_instructions` is a user's focus for the summary; `callbacks` is where a retried
    /// request reports itself, so the session can emit `summarization_retry_*`; `signal` cancels the
    /// request.
    async fn summarize(
        &self,
        preparation: &CompactionPreparation,
        auth: &SummarizationAuth,
        custom_instructions: Option<&str>,
        callbacks: Option<&dyn dpi_ai::RetryCallbacks>,
        signal: &dpi_ai_core::CancelToken,
    ) -> Result<CompactionSummary, CompactionFailure>;
}

/// What a compaction would summarize, `CompactionPreparation`.
#[derive(Clone, Debug, PartialEq)]
pub struct CompactionPreparation {
    /// The first entry the summary keeps verbatim.
    pub first_kept_entry_id: String,
    /// The messages the summary replaces.
    pub messages_to_summarize: Vec<AgentMessage>,
    /// Messages of the split turn's prefix, when the cut point falls inside a turn.
    pub turn_prefix_messages: Vec<AgentMessage>,
    /// Whether the cut point split a turn.
    pub is_split_turn: bool,
    /// The context size before compaction.
    pub tokens_before: f64,
    /// The previous summary, when this compaction extends one.
    pub previous_summary: Option<String>,
    /// The files the summarized messages read and modified, including the previous boundary's.
    ///
    /// Carried because the summary's footer is built from it: recomputing it at the call site would
    /// lose what the previous compaction recorded, which is exactly the history a second compaction
    /// no longer has messages for.
    pub file_ops: crate::core::compaction::utils::FileOperations,
}

/// What a summarization call produced.
#[derive(Clone, Debug, PartialEq)]
pub struct CompactionSummary {
    /// The summary text.
    pub summary: String,
    /// Usage from the request.
    pub usage: Option<Usage>,
    /// Whatever the summarizer attached for its renderer.
    pub details: Option<JsonValue>,
}

/// Why a summarization call failed.
#[derive(Clone, Debug, PartialEq)]
pub struct CompactionFailure {
    /// The failure a user reads.
    pub message: String,
    /// Whether the caller cancelled it.
    pub aborted: bool,
}

impl CompactionFailure {
    /// A failure with its message.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            aborted: false,
        }
    }

    /// A cancellation.
    #[must_use]
    pub fn aborted() -> Self {
        Self {
            message: "Compaction cancelled".to_owned(),
            aborted: true,
        }
    }
}

/// A branch summary generated for tree navigation.
#[derive(Clone, Debug, PartialEq)]
pub struct BranchSummary {
    /// The summary text.
    pub summary: String,
    /// Usage from the request.
    pub usage: Option<Usage>,
    /// The files the abandoned branch read.
    pub read_files: Vec<String>,
    /// The files it modified.
    pub modified_files: Vec<String>,
}

/// Generates a branch summary, `generateBranchSummary`.
#[async_trait::async_trait]
pub trait BranchSummarizer: Send + Sync {
    /// Summarizes `entries`, which are the entries the navigation abandons.
    async fn summarize(
        &self,
        entries: &[SessionEntry],
        auth: &SummarizationAuth,
        custom_instructions: Option<&str>,
        replace_instructions: bool,
        callbacks: Option<&dyn dpi_ai::RetryCallbacks>,
        signal: &dpi_ai_core::CancelToken,
    ) -> Result<BranchSummary, CompactionFailure>;
}

/// The resource loader: skills, prompt templates, extension paths and the prompt text they carry.
///
/// `core/resource-loader.ts` reaches `dpi-tui` (for terminal capabilities) and the theme module, so it
/// is excluded from this crate. The session only reads its answers and re-runs discovery after a
/// reload, which is what this trait states.
pub trait ResourceProvider: Send + Sync {
    /// The prompt text the user configured, if any.
    fn system_prompt(&self) -> Option<String>;
    /// Additional prompt blocks, joined with a blank line by the session.
    fn append_system_prompt(&self) -> Vec<String>;
    /// The skills that can be invoked with `/skill:name`.
    fn skills(&self) -> Vec<Skill>;
    /// The loaded context files (`AGENTS.md` and its kin).
    fn context_files(&self) -> Vec<ContextFile>;
    /// The file-based prompt templates.
    fn prompt_templates(&self) -> Vec<PromptTemplate>;
    /// Re-runs discovery, so a reload sees added or removed resources.
    fn reload(&self);
}

/// One loaded skill.
#[derive(Clone, Debug, PartialEq)]
pub struct Skill {
    /// The name `/skill:name` uses.
    pub name: String,
    /// The one-line description the prompt lists.
    pub description: String,
    /// The skill file, which expansion reads.
    pub file_path: String,
    /// The directory references in the skill body are relative to.
    pub base_dir: String,
    /// Where it came from, which `/skill:name` and RPC `get_skills` report.
    pub source_info: Option<SourceInfo>,
}

/// One loaded context file.
#[derive(Clone, Debug, PartialEq)]
pub struct ContextFile {
    /// The file's path, which the prompt shows.
    pub path: String,
    /// Its contents.
    pub content: String,
}

/// One file-based prompt template.
#[derive(Clone, Debug, PartialEq)]
pub struct PromptTemplate {
    /// The template's name, without the leading slash.
    pub name: String,
    /// Its one-line description.
    pub description: String,
    /// Its body, with argument placeholders expanded on use.
    pub content: String,
    /// Where it came from, which RPC `get_commands` reports.
    pub source_info: Option<SourceInfo>,
}

/// Expands a `/name args` prompt template, `expandPromptTemplate`.
///
/// A free function rather than a trait method: templating is text arithmetic with no host state, so
/// the caller supplies the table and the port keeps the rule in one place.
#[must_use]
pub fn expand_prompt_template(text: &str, templates: &[PromptTemplate]) -> String {
    let Some(rest) = text.strip_prefix('/') else {
        return text.to_owned();
    };
    let (name, args) = match rest.split_once(' ') {
        Some((name, args)) => (name, args),
        None => (rest, ""),
    };
    let Some(template) = templates.iter().find(|template| template.name == name) else {
        return text.to_owned();
    };
    expand_arguments(&template.content, args)
}

/// Substitutes a template body's argument placeholders.
///
/// `$ARGUMENTS` is the whole argument string; `$1`..`$9` are the positional arguments, split with
/// bash quoting rules; `$@` is every argument joined by one space. A placeholder with no matching
/// argument expands to the empty string, which is what a template author expects from
/// `"review $1"` with no argument.
fn expand_arguments(content: &str, args: &str) -> String {
    let parsed = parse_command_args(args);
    let mut out = String::with_capacity(content.len());
    let mut rest = content;
    while let Some(index) = rest.find('$') {
        out.push_str(&rest[..index]);
        let after = &rest[index + 1..];
        if let Some(tail) = after.strip_prefix("ARGUMENTS") {
            out.push_str(args);
            rest = tail;
            continue;
        }
        if let Some(tail) = after.strip_prefix('@') {
            out.push_str(&parsed.join(" "));
            rest = tail;
            continue;
        }
        let digit_end = after
            .char_indices()
            .take_while(|(_, character)| character.is_ascii_digit())
            .map(|(offset, character)| offset + character.len_utf8())
            .last();
        if let Some(end) = digit_end {
            let index = after[..end].parse::<usize>().unwrap_or(0);
            if let Some(argument) = index.checked_sub(1).and_then(|index| parsed.get(index)) {
                out.push_str(argument);
            }
            rest = &after[end..];
            continue;
        }
        // A lone `$` is literal text, as it is in the original's replacement.
        out.push('$');
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Splits a command line into arguments with bash quoting rules, `parseCommandArgs`.
///
/// Quotes only open at the start of an argument, so an apostrophe inside a word stays literal; a
/// backslash before the open quote's character keeps it; an unclosed quote is re-read as literal
/// text from where it opened, which is what the original does rather than failing.
#[must_use]
pub fn parse_command_args(args: &str) -> Vec<String> {
    let mut arguments = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut quote: Option<char> = None;
    let mut quote_start = 0;
    let characters: Vec<char> = args.chars().collect();
    let mut index = 0;
    while index < characters.len() {
        let character = characters[index];
        if let Some(open) = quote {
            if character == '\\' && characters.get(index + 1) == Some(&open) {
                current.push(open);
                index += 2;
                continue;
            }
            if character == open {
                quote = None;
            } else {
                current.push(character);
            }
        } else if (character == '"' || character == '\'') && !started {
            quote = Some(character);
            quote_start = index;
            started = true;
        } else if character.is_whitespace() {
            if started {
                arguments.push(std::mem::take(&mut current));
                started = false;
            }
        } else {
            current.push(character);
            started = true;
        }
        index += 1;
    }
    if quote.is_some() {
        // An unclosed quote: everything from where it opened is text, including the quote itself.
        current.clear();
        started = false;
        for character in &characters[quote_start..] {
            if character.is_whitespace() && !started {
                continue;
            }
            current.push(*character);
            started = true;
        }
    }
    if started {
        arguments.push(current);
    }
    arguments
}

/// Whether a theme name is one this build can render.
///
/// The original asks `getThemeByName(name) !== undefined` to validate an export's theme. The theme
/// registry is the parent slice's work, so the session takes one function instead of the registry:
/// the only question it asks is whether the name exists.
pub type ThemeNameExists = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Writing a session out, `exportSessionToHtml` and `exportSessionToJsonl`.
///
/// Both live in modules this crate excludes (`core/export-html` needs the TUI's renderers,
/// `core/session-export` is `AiDispatch`-blocked through the transcript's model types), so the session
/// states what it asks of them and a host supplies the writer. A session with no writer reports that
/// exporting is unavailable rather than writing a partial file.
pub trait SessionExporter: Send + Sync {
    /// Writes the session as HTML and returns the path.
    ///
    /// `output_path` is where the user asked for it (`/export [path]`), resolved by the writer; `None`
    /// asks for the default name the original derives from the session file.
    fn to_html(
        &self,
        store: &dyn SessionStore,
        theme_name: Option<&str>,
        output_path: Option<&str>,
    ) -> Result<String, String>;
    /// Writes the session as HTML, with the live agent's system prompt and tool list.
    ///
    /// The original's `/export` renders the session it is running: the document carries
    /// `systemPrompt` and `tools`, which `/export` from a file cannot know. A host that has no live
    /// state keeps the file-only document, which is why this defaults to [`SessionExporter::to_html`].
    fn to_html_with_state(
        &self,
        store: &dyn SessionStore,
        theme_name: Option<&str>,
        output_path: Option<&str>,
        state: Option<&dpi_agent::AgentState>,
    ) -> Result<String, String> {
        let _ = state;
        self.to_html(store, theme_name, output_path)
    }

    /// Writes the current branch as JSONL and returns the path.
    fn to_jsonl(
        &self,
        store: &dyn SessionStore,
        output_path: Option<&str>,
    ) -> Result<String, String>;
}

/// Asks the model to describe what went wrong, for a bug report, `generateBugReportSummary`.
pub trait BugReporter: Send + Sync {
    /// Produces the summary text.
    fn summarize(
        &self,
        auth: &SummarizationAuth,
        messages: &[AgentMessage],
        hint: Option<&str>,
        signal: &dpi_ai_core::CancelToken,
    ) -> Result<String, CompactionFailure>;
}

/// A finished bash command's outcome, `BashResult` from `core/bash-executor.ts`.
///
/// That module is excluded (it reaches the TUI through its renderers and a tool definition), so the shape
/// the session records is stated here. A host that runs commands fills it in; the session only turns it into
/// a transcript entry.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BashResult {
    /// The command's combined output.
    pub output: String,
    /// The exit code, or `None` when it never exited normally.
    pub exit_code: Option<i64>,
    /// Whether it was cancelled.
    pub cancelled: bool,
    /// Whether the output was truncated.
    pub truncated: bool,
    /// Where the full output was saved, when it was truncated and could be.
    pub full_output_path: Option<String>,
    /// Why the full output could not be saved, when it was truncated and could not be.
    pub full_output_error: Option<String>,
}

/// The cache warmer, `CacheWarmer`'s five members the session uses.
pub trait CacheWarmer: Send + Sync {
    /// Stops any warming in flight.
    fn cancel(&self);
    /// Whether a request is being kept warm, and why the policy decided so.
    fn is_warming(&self) -> bool;
    /// The run settled, so a new prompt cache entry may now be worth keeping.
    fn on_agent_settled(&self);
    /// The session's mode changed.
    fn on_mode_changed(&self);
    /// Keeps the cache entry `request` wrote warm while `is_current` holds, `start`.
    ///
    /// Called from the transport wrapper for every session request - the ones that replace the prompt
    /// cache entry - and never for a compaction or summarizer request, which route to their own ids.
    fn start(
        &self,
        _request: crate::core::cache_warmer::CacheWarmRequest,
        _is_current: Arc<dyn Fn() -> bool + Send + Sync>,
    ) {
    }

    /// The status `/session` renders, `CacheWarmer.status`.
    ///
    /// `None` for a host with no warmer, which the original spells
    /// `Inactive (cache warming unavailable)`.
    fn status(&self) -> Option<crate::core::cache_warmer::CacheWarmingStatus> {
        None
    }

    /// Registers the callback a warmed entry reaches.
    ///
    /// The original assigns `onWarmed`; a trait method is the Rust shape, and the session calls it
    /// once at construction and clears it at dispose.
    fn set_on_warmed(&self, callback: Option<WarmedCallback>);
}

/// What a finished warm-up reports: the entry it appended.
pub type WarmedCallback = Arc<dyn Fn(String) + Send + Sync>;

/// The clock a session reads for every timestamp it writes.
///
/// Re-exported from `dpi-agent` rather than restated: a session and an agent writing different clocks
/// would timestamp one conversation's messages from two sources.
pub use dpi_agent::Clock;
