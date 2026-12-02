// The session: a cloneable handle on one conversation, its agent, and the surface the modes drive.
//
// `AgentSession` in the original is one class of forty fields and ninety methods. Four of its groups are
// their own files here - the turn loop ([`super::turns`]), prompt intake ([`super::prompt`]), compaction
// ([`super::compaction`]) and tree navigation ([`super::navigation`]) - and what remains is this file:
// construction, the accessors a mode reads, model and thinking selection, the tool registry, retry and
// compaction entry points, bash, session management and disposal.
//
// ## The handle, and why `Deref`
//
// The agent's hooks need the session, and the session owns the agent, so both sides reach the same
// `Arc<SessionCore>` and the hooks hold it through a [`HookSlot`]. [`AgentSession`] is a cloneable handle
// whose `Deref` target is that core, so a mode calls the core's methods directly rather than through a
// forwarding layer.
//
// ## Construction, and the one deviation
//
// The original's `AgentSessionConfig` carries a ready-made `Agent`, because Rust-less TypeScript can
// assign `agent.beforeToolCall = …` after the fact. Rust cannot: an `Agent` takes its hooks at
// construction. So [`AgentSession::create`] builds both, in the original's order (session config, then
// agent, then install the session into the hook slot), and [`AgentSession::attach`] exists for a caller
// that already built an agent over its own slot. A caller therefore cannot hand this session an agent
// whose hooks belong to something else, which is a real difference from `config.agent` and is stated
// rather than hidden.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use dpi_agent::{Agent, AgentMessage, AgentOptions, CancelToken};
use dpi_ai_core::{AssistantMessage, Model, ModelThinkingLevel};

use crate::core::agent_session::SessionError;
use crate::core::agent_session::config::{
    ContextUsage, CycleDirection, ModelCycleResult, ModelMutationOptions, SessionDependencies,
    SessionStats,
};
use crate::core::agent_session::events::AgentSessionEvent;
use crate::core::agent_session::extensions::ExtensionRuntime;
use crate::core::agent_session::hooks::{HookSlot, SessionHooks};
use crate::core::agent_session::model_selection;
use crate::core::agent_session::seams::{
    ResolvedAuth, ScopedModel, SessionEntry, SessionStore, SettingsStore, SummarizationAuth,
};
use crate::core::agent_session::state::{Activity, SessionState, SharedState};
use crate::core::agent_session::tools::{ToolDefinition, ToolExposure, ToolFilters, ToolRegistry};
use crate::extensions::{ExtensionError, ExtensionHost, ExtensionMode};
use crate::messages::convert_to_llm;

/// A subscriber to the session's events.
pub type Listener = Arc<dyn Fn(&AgentSessionEvent) + Send + Sync>;

/// The subscription table a session publishes through.
pub(crate) type Listeners = Mutex<Vec<(u64, Listener)>>;

/// Delivers one event to a subscription table, in subscription order.
///
/// Free rather than a method because two callers publish: the session itself, and the retry observer a
/// summarization call reports through. The observer holds the table rather than the session, so a
/// retry that outlives its session cannot resurrect it.
pub(crate) fn deliver(listeners: &Listeners, event: &AgentSessionEvent) {
    let listeners: Vec<Listener> = listeners
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .map(|(_, listener)| Arc::clone(listener))
        .collect();
    for listener in listeners {
        listener(event);
    }
}

/// A cloneable handle on a session.
#[derive(Clone)]
pub struct AgentSession {
    core: Arc<SessionCore>,
}

impl std::fmt::Debug for AgentSession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.core, formatter)
    }
}

impl std::ops::Deref for AgentSession {
    type Target = SessionCore;

    fn deref(&self) -> &Self::Target {
        &self.core
    }
}

impl AgentSession {
    /// The core behind the handle, for a task that needs to own it.
    #[must_use]
    pub fn core(&self) -> Arc<SessionCore> {
        Arc::clone(&self.core)
    }

    /// The handle for a core that already exists.
    #[must_use]
    pub fn from_core(core: Arc<SessionCore>) -> Self {
        Self { core }
    }

    /// Builds a session and its agent.
    ///
    /// `agent_options` is the caller's; its `hooks` and `tool_hooks` are replaced by the session's,
    /// because the session owns the hooks it drives. Everything else - the transport, the initial state,
    /// the queue modes, the identity - is the caller's.
    #[must_use]
    pub fn create(deps: SessionDependencies, mut agent_options: AgentOptions) -> Self {
        let slot = HookSlot::new();
        let hooks = Arc::new(SessionHooks::new(Arc::clone(&slot)));
        agent_options.hooks = hooks.clone();
        agent_options.tool_hooks = hooks;
        // `abort()` has to reach the request in flight, and `StreamFn`'s options carry no signal, so
        // the transport is wrapped: each request installs a token here and the wrapper ends its
        // stream when that token is cancelled.
        let in_flight: crate::core::agent_session::abort_stream::InFlight =
            Arc::new(std::sync::Mutex::new(None));
        agent_options.stream_fn = Arc::new(
            crate::core::agent_session::abort_stream::AbortableStream::new(
                agent_options.stream_fn,
                Arc::clone(&in_flight),
                Arc::clone(&deps.clock),
            ),
        );
        // `core/sdk.ts` arms the warmer from inside the agent's `streamFn`: a session request replaces
        // the prompt cache entry, so it is the one that restarts warming. The wrapper also needs the
        // agent handle for its `is_current` check, which cannot exist until the agent does.
        let (stream_fn, warming_agent): (
            Arc<dyn dpi_agent::StreamFn>,
            Option<crate::core::cache_warmer::AgentSlot>,
        ) = match deps.cache_warmer.as_ref() {
            Some(warmer) => {
                let agent_slot: crate::core::cache_warmer::AgentSlot =
                    Arc::new(std::sync::Mutex::new(std::sync::Weak::new()));
                let wrapped = Arc::new(crate::core::cache_warmer::WarmingStream::new(
                    Arc::clone(&agent_options.stream_fn),
                    Arc::clone(warmer),
                    Arc::clone(&agent_slot),
                    deps.store.session_id(),
                ));
                (wrapped, Some(agent_slot))
            }
            None => (Arc::clone(&agent_options.stream_fn), None),
        };
        agent_options.stream_fn = stream_fn;
        let agent = Arc::new(Agent::new(agent_options));
        if let Some(agent_slot) = warming_agent {
            if let Ok(mut handle) = agent_slot.lock() {
                *handle = Arc::downgrade(&agent);
            }
        }
        Self::build(deps, agent, slot, Some(in_flight))
    }

    /// Attaches to an agent built with [`SessionHooks`] over `slot`.
    ///
    /// Passing a slot the agent's hooks do not read yields a session whose hooks do nothing; that is the
    /// contract, and it is why the slot rather than the hooks is what this takes.
    #[must_use]
    pub fn attach(deps: SessionDependencies, agent: Arc<Agent>, slot: Arc<HookSlot>) -> Self {
        Self::build(deps, agent, slot, None)
    }

    /// The shared construction path.
    fn build(
        deps: SessionDependencies,
        agent: Arc<Agent>,
        slot: Arc<HookSlot>,
        in_flight: Option<crate::core::agent_session::abort_stream::InFlight>,
    ) -> Self {
        let filters = ToolFilters::from_flags(
            deps.allowed_tool_names.as_deref(),
            deps.excluded_tool_names.as_deref(),
        );
        // `this._scopedModels = config.scopedModels ?? []`: the dependency is the seed, the core holds
        // the live list, because a host replaces it after construction.
        let scoped_models = Mutex::new(deps.scoped_models.clone());
        let core = Arc::new(SessionCore {
            agent,
            builtin_tool_names: deps
                .builtin_tools
                .iter()
                .map(|definition| definition.name().to_owned())
                .collect(),
            filters,
            shared: SharedState::new(),
            registry: Mutex::new(ToolRegistry::new()),
            listeners: Arc::new(Mutex::new(Vec::new())),
            next_listener: Mutex::new(0),
            stream_in_flight: in_flight.unwrap_or_else(|| Arc::new(std::sync::Mutex::new(None))),
            base_prompt: Mutex::new(Default::default()),
            agent_subscription: Mutex::new(None),
            scoped_models,
            live_definitions: Mutex::new(Vec::new()),
            discovered_skills: Mutex::new(Vec::new()),
            deps,
        });
        slot.install(&core);
        core.install_initial_state();
        core.subscribe_to_agent();
        Self { core }
    }
}

/// The session's implementation: every method a mode calls, and the state those methods share.
///
/// The fields are private because the invariants they hold together - the phase, the queue contents and
/// the abort flag - are what [`SharedState`] exists to keep consistent.
pub struct SessionCore {
    pub(crate) deps: SessionDependencies,
    pub(crate) agent: Arc<Agent>,
    pub(crate) shared: Arc<SharedState>,
    pub(crate) registry: Mutex<ToolRegistry>,
    pub(crate) filters: ToolFilters,
    pub(crate) listeners: Arc<Listeners>,
    pub(crate) next_listener: Mutex<u64>,
    /// The token of the provider request in flight, cancelled by [`AgentSession::abort`].
    pub(crate) stream_in_flight: crate::core::agent_session::abort_stream::InFlight,
    pub(crate) base_prompt: Mutex<crate::core::agent_session::config::PromptOptionsState>,
    /// The names of the built-in tools, so a restored loadout can treat a late-registered extension tool
    /// differently from a built-in.
    pub(crate) builtin_tool_names: BTreeSet<String>,
    /// The agent-event subscription, held so it is not dropped.
    ///
    /// `Agent::subscribe` unsubscribes on drop, so a handle nobody holds would silence the session's whole
    /// event path. It is installed once and lives as long as the core.
    pub(crate) agent_subscription: Mutex<Option<dpi_agent::agent::Subscription>>,
    /// The live cycle list, `_scopedModels`.
    ///
    /// Seeded from [`SessionDependencies::scoped_models`] at construction and replaced by
    /// [`SessionCore::set_scoped_models`], which is why it is not the dependency's `Vec`: a host's
    /// `/scoped-models` menu changes the cycle through the session handle it already holds.
    pub(crate) scoped_models: Mutex<Vec<ScopedModel>>,
    /// The definitions an extension registered on the live session, `dpi.registerTool`.
    ///
    /// [`SessionCore::refresh_tool_registry`] rebuilds the registry from the extension service and the
    /// built-in list, and a replace prunes anything else - so a tool a live extension added (an MCP
    /// server's, whose definitions live here rather than in the service) would silently disappear on
    /// the next rebuild. The original keeps those in `extensionService.registeredTools`, which the
    /// rebuild reads; this is the same set, kept where the rebuild can see it.
    pub(crate) live_definitions: Mutex<Vec<ToolDefinition>>,
    /// Skills and prompt templates an extension offered from `resources_discover`.
    ///
    /// The original applies the returned paths to its resource loader, so they are in the prompt
    /// from the next request on. The port's `deps.resources` is a fixed provider, so an overlay is
    /// what carries them: the snapshot chains these after the provider's own list.
    pub(crate) discovered_skills: Mutex<Vec<crate::core::agent_session::seams::Skill>>,
}

impl std::fmt::Debug for SessionCore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionCore")
            .field("session_id", &self.deps.store.session_id())
            .field("is_streaming", &self.is_streaming())
            .field("active_tools", &self.active_tool_names())
            .finish_non_exhaustive()
    }
}

impl SessionCore {
    /// Applies the session's initial tool set and prompt options.
    fn install_initial_state(self: &Arc<Self>) {
        if let Some(warmer) = &self.deps.cache_warmer {
            let weak = Arc::downgrade(self);
            warmer.set_on_warmed(Some(Arc::new(move |entry_id| {
                if let Some(core) = weak.upgrade() {
                    core.publish(AgentSessionEvent::EntryAppended { entry_id });
                }
            })));
        }
        self.sync_queue_modes_from_settings();
        let initial = self
            .deps
            .initial_active_tool_names
            .clone()
            .unwrap_or_else(default_active_tool_names);
        let mut initial = initial;
        initial.retain(|name| self.filters.allows(name));
        let mut next = initial.clone();
        // Session start activates every extension tool that activates on registration, which is what
        // `includeAllExtensionTools: true` does.
        self.refresh_tool_registry(Some(&mut next));
    }

    // =====================================================================
    // Read-only accessors
    // =====================================================================

    /// The session's dependencies, for a host that needs the clock, the store or the workspace.
    #[must_use]
    pub fn dependencies(&self) -> &SessionDependencies {
        &self.deps
    }

    /// The agent this session drives.
    #[must_use]
    pub fn agent(&self) -> &Arc<Agent> {
        &self.agent
    }

    /// The transcript store.
    #[must_use]
    pub fn store(&self) -> &Arc<dyn SessionStore> {
        &self.deps.store
    }

    /// The settings store.
    #[must_use]
    pub fn settings(&self) -> &Arc<dyn SettingsStore> {
        &self.deps.settings
    }

    /// The extension runtime.
    #[must_use]
    pub fn extensions(&self) -> &Arc<dyn ExtensionRuntime> {
        &self.deps.extensions
    }

    /// The current model, when one is selected.
    ///
    /// The agent starts with `dpi_agent::agent::default_model()`, a deliberately unusable placeholder; a session
    /// whose model is still that placeholder has no selection, which is the original's
    /// `state.model === undefined`.
    #[must_use]
    pub fn model(&self) -> Option<Model> {
        let model = self.agent.model();
        let placeholder = dpi_agent::agent::default_model();
        let is_placeholder = model.id == placeholder.id && model.provider == placeholder.provider;
        (!is_placeholder).then_some(model)
    }

    /// The current thinking level.
    #[must_use]
    pub fn thinking_level(&self) -> ModelThinkingLevel {
        crate::core::agent_session::hooks::model_thinking_level(self.agent.thinking_level())
    }

    /// The levels the current model accepts.
    #[must_use]
    pub fn available_thinking_levels(&self) -> Vec<ModelThinkingLevel> {
        model_selection::available_levels(self.model().as_ref())
    }

    /// Whether the current model reasons.
    #[must_use]
    pub fn supports_thinking(&self) -> bool {
        model_selection::supports_thinking(self.model().as_ref())
    }

    /// Under a virtual selection, the physical model and level of the latest response.
    #[must_use]
    pub fn routed_model(&self) -> Option<(Model, Option<ModelThinkingLevel>)> {
        let model = self.model()?;
        if !self.deps.models.is_virtual(&model) {
            return None;
        }
        let latest = self
            .agent
            .messages()
            .into_iter()
            .rev()
            .find_map(|message| message.as_assistant().cloned())?;
        let physical = self
            .deps
            .models
            .get_physical_model(latest.provider.as_str(), &latest.model)?;
        Some((physical, latest.thinking_level))
    }

    /// Whether a run is in flight.
    #[must_use]
    pub fn is_streaming(&self) -> bool {
        self.shared.with(|state| state.has_run())
    }

    /// Whether nothing is running: no run, no compaction, no branch summary.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        !self.is_streaming() && !self.is_compacting()
    }

    /// Whether a compaction or branch summary is running.
    #[must_use]
    pub fn is_compacting(&self) -> bool {
        self.shared.with(|state| state.maintenance.is_compacting())
    }

    /// Whether a retry sleep is in progress.
    #[must_use]
    pub fn is_retrying(&self) -> bool {
        self.shared
            .with(|state| matches!(state.activity, Activity::Retrying { .. }))
    }

    /// The current retry attempt, `0` when not retrying.
    #[must_use]
    pub fn retry_attempt(&self) -> u32 {
        self.shared.with(|state| state.retry_attempt)
    }

    /// The transcript, including custom entries.
    #[must_use]
    pub fn messages(&self) -> Vec<AgentMessage> {
        self.agent.messages()
    }

    /// The current effective system prompt.
    #[must_use]
    pub fn system_prompt(&self) -> String {
        let options = self.shared.with(|state| {
            state
                .run_prompt_options
                .clone()
                .unwrap_or_else(|| state.base_prompt_options.clone())
        });
        self.deps
            .prompt_builder
            .render(&options, &self.resource_snapshot())
    }

    /// The session's file, when it has one.
    #[must_use]
    pub fn session_file(&self) -> Option<String> {
        self.deps.store.session_file()
    }

    /// The session's id.
    #[must_use]
    pub fn session_id(&self) -> String {
        self.deps.store.session_id()
    }

    /// The session's display name.
    #[must_use]
    pub fn session_name(&self) -> Option<String> {
        self.deps.store.session_name()
    }

    /// The models `Ctrl+P` cycles through, `scopedModels`.
    ///
    /// Owned rather than borrowed: the list is replaced through [`Self::set_scoped_models`] while a
    /// renderer holds the same session handle, so the live copy sits behind a mutex. A cycle list is a
    /// handful of models, so an owned answer costs less than a guard a caller would hold across a render.
    #[must_use]
    pub fn scoped_models(&self) -> Vec<ScopedModel> {
        self.scoped_models
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Replaces the cycle list, `setScopedModels`.
    ///
    /// `&self` because the original's callers hold the session and call this on it: the
    /// `/scoped-models` menu updates the running session through the same handle it renders from, which
    /// the original spells as a field assignment and this as a lock. The cycle itself needs no rebuild -
    /// [`Self::cycle_model`] derives it from this list and the available models on every call - and the
    /// original publishes no event for the change, so neither does this: an extension that asks
    /// `getScopedModels` reads the new list the next time it asks.
    pub fn set_scoped_models(&self, scoped: Vec<ScopedModel>) {
        *self
            .scoped_models
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = scoped;
    }

    /// The file-based prompt templates.
    #[must_use]
    pub fn prompt_templates(&self) -> Vec<crate::core::agent_session::seams::PromptTemplate> {
        self.deps.resources.prompt_templates()
    }

    /// How queued steering messages are delivered.
    #[must_use]
    pub fn steering_mode(&self) -> dpi_agent::QueueMode {
        self.agent.steering_mode()
    }

    /// How queued follow-up messages are delivered.
    #[must_use]
    pub fn follow_up_mode(&self) -> dpi_agent::QueueMode {
        self.agent.follow_up_mode()
    }

    /// How many user messages are queued.
    #[must_use]
    pub fn pending_message_count(&self) -> usize {
        self.shared.with(|state| state.queues.pending_count())
    }

    /// The queued steering texts.
    #[must_use]
    pub fn steering_messages(&self) -> Vec<String> {
        self.shared.with(|state| state.queues.steering.clone())
    }

    /// The queued follow-up texts.
    #[must_use]
    pub fn follow_up_messages(&self) -> Vec<String> {
        self.shared.with(|state| state.queues.follow_up.clone())
    }

    /// Whether auto-compaction is enabled.
    #[must_use]
    pub fn auto_compaction_enabled(&self) -> bool {
        self.deps.settings.compaction_enabled()
    }

    /// Whether auto-retry is enabled.
    #[must_use]
    pub fn auto_retry_enabled(&self) -> bool {
        self.deps.settings.retry_enabled()
    }

    /// Whether a bash command is running.
    #[must_use]
    pub fn is_bash_running(&self) -> bool {
        self.shared.with(|state| !state.bash_aborts.is_empty())
    }

    /// Whether bash results are waiting to be flushed.
    #[must_use]
    pub fn has_pending_bash_messages(&self) -> bool {
        self.shared
            .with(|state| !state.queues.pending_bash.is_empty())
    }

    /// The extension mode the session runs in.
    #[must_use]
    pub fn extension_mode(&self) -> ExtensionMode {
        self.deps.extensions.mode()
    }

    /// Whether extensions handle an event tag.
    #[must_use]
    pub fn has_extension_handlers(&self, tag: &str) -> bool {
        self.deps.extensions.has_handlers(tag)
    }

    /// The session's statistics, `getSessionStats`.
    #[must_use]
    pub fn session_stats(&self) -> SessionStats {
        let usage = self.context_usage();
        crate::core::agent_session::stats::session_stats(self.deps.store.as_ref(), usage)
    }

    /// How much context the conversation occupies now, `getContextUsage`.
    #[must_use]
    pub fn context_usage(&self) -> Option<ContextUsage> {
        let model = self.limits_model();
        crate::core::agent_session::stats::context_usage(self.deps.store.as_ref(), model.as_ref())
    }

    /// The cache warmer's status, `cacheWarmingStatus` - what `/session` renders.
    ///
    /// `None` for a host with no warmer wired, which the original spells
    /// `Inactive (cache warming unavailable)`.
    #[must_use]
    pub fn cache_warming_status(&self) -> Option<crate::core::cache_warmer::CacheWarmingStatus> {
        self.deps
            .cache_warmer
            .as_ref()
            .and_then(|warmer| warmer.status())
    }

    /// `getCacheWarmingMode`: the settings file's `cacheWarming`, defaulting to `idle`.
    #[must_use]
    pub fn cache_warming_mode(&self) -> crate::core::cache_warmer::CacheWarmingMode {
        self.deps.settings.cache_warming_mode()
    }

    /// The text of the last assistant reply, for `/copy`.
    #[must_use]
    pub fn last_assistant_text(&self) -> Option<String> {
        crate::core::agent_session::stats::last_assistant_text(&self.agent.messages())
    }

    // =====================================================================
    // Event subscription
    // =====================================================================

    /// Subscribes a listener; the returned [`Subscription`] unsubscribes on drop.
    #[must_use]
    pub fn subscribe<F>(&self, listener: F) -> Subscription
    where
        F: Fn(&AgentSessionEvent) + Send + Sync + 'static,
    {
        let id = {
            let mut next = self
                .next_listener
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *next += 1;
            *next
        };
        self.listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((id, Arc::new(listener)));
        Subscription {
            id,
            listeners: self.listeners.clone(),
        }
    }

    /// Publishes an event to every listener, in subscription order.
    ///
    /// Synchronous, which is what the original's `_emit` does: a listener that appends to a `Vec` sees
    /// every event, and one that mutates a UI runs before the next event is produced. The listener list is
    /// copied first because a listener may subscribe or unsubscribe while it runs.
    pub(crate) fn publish(&self, event: AgentSessionEvent) {
        deliver(&self.listeners, &event);
    }

    /// Publishes the queue state after a change.
    pub(crate) fn publish_queue(&self) {
        let (steering, follow_up) = self.shared.with(|state| {
            (
                state.queues.steering.clone(),
                state.queues.follow_up.clone(),
            )
        });
        self.publish(AgentSessionEvent::QueueUpdate {
            steering,
            follow_up,
        });
    }

    /// Publishes an event to the extension runtime and reports handler failures.
    pub(crate) async fn dispatch_extension(&self, event: crate::extensions::ExtensionEvent) {
        let host = self.extension_host();
        match self.deps.extensions.emit(&event, &host).await {
            Ok(_) => {}
            Err(errors) => {
                for error in errors {
                    self.deps.extensions.report_error(error);
                }
            }
        }
    }

    /// The extension host this session presents.
    #[must_use]
    pub fn extension_host(&self) -> SessionHost<'_> {
        SessionHost::new(self)
    }

    // =====================================================================
    // Model and thinking selection
    // =====================================================================

    /// Sets the model, recording it on the branch and applying its level.
    ///
    /// # Errors
    ///
    /// [`SessionError::NoAuth`] when the provider has no credentials: the original refuses the switch
    /// rather than selecting a model that cannot answer.
    pub async fn set_model(
        &self,
        model: Model,
        options: ModelMutationOptions,
    ) -> Result<(), SessionError> {
        if !self.deps.models.check_auth(model.provider.as_str()).await {
            return Err(SessionError::NoAuth {
                provider: model.provider.to_string(),
                message: format!("No API key for {}/{}", model.provider, model.id),
            });
        }
        let previous = self.model();
        let level = model_selection::level_for_model_switch(
            self.deps.settings.as_ref(),
            Some(&model),
            None,
            self.thinking_level(),
        );
        self.apply_model_selection(&model, options);
        self.set_thinking_level(level, options);
        self.emit_model_select(&model, previous.as_ref(), "set")
            .await;
        Ok(())
    }

    /// Applies a switch's non-level effects: the agent state, the branch record, the stored default.
    fn apply_model_selection(&self, model: &Model, options: ModelMutationOptions) {
        self.agent.set_model(model.clone());
        self.deps
            .store
            .append_model_change(model.provider.as_str(), &model.id);
        if options.persist {
            self.deps
                .settings
                .set_default_model_and_provider(model.provider.as_str(), &model.id);
            self.add_persisted_default_to_scope(model);
        }
    }

    /// Adds a persisted model to a non-empty cycle list and to the enabled patterns.
    ///
    /// Only when the list is non-empty: an empty list means "every model", and adding one would narrow it.
    /// The entry joins the list *before* the patterns are read, which is the original's order: a saved
    /// default with no `enabledModels` still becomes part of the cycle for the rest of the session.
    fn add_persisted_default_to_scope(&self, model: &Model) {
        {
            let mut scoped = self
                .scoped_models
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if scoped.is_empty() {
                return;
            }
            if scoped
                .iter()
                .any(|entry| entry.model.provider == model.provider && entry.model.id == model.id)
            {
                return;
            }
            scoped.push(ScopedModel {
                model: model.clone(),
                thinking_level: None,
            });
        }
        let Some(enabled) = self.deps.settings.enabled_models() else {
            return;
        };
        if enabled.is_empty() {
            return;
        }
        let reference = format!("{}/{}", model.provider, model.id);
        if enabled
            .iter()
            .any(|pattern| pattern.eq_ignore_ascii_case(&reference))
        {
            return;
        }
        let mut enabled = enabled;
        enabled.push(reference);
        self.deps.settings.set_enabled_models(enabled);
    }

    /// Cycles to the next or previous model.
    ///
    /// # Errors
    ///
    /// [`SessionError::NoAuth`] when the target model cannot authenticate, which is why a cycle is
    /// fallible in a way a pure index walk is not.
    pub async fn cycle_model(
        &self,
        direction: CycleDirection,
        options: ModelMutationOptions,
    ) -> Result<Option<ModelCycleResult>, SessionError> {
        let current = self.model();
        let scoped = self.scoped_models();
        let next = model_selection::next_model(
            &scoped,
            &self.deps.models.available_models(),
            current.as_ref(),
            direction,
        );
        let Some(next) = next else {
            return Ok(None);
        };
        if !self
            .deps
            .models
            .check_auth(next.model.provider.as_str())
            .await
        {
            return Err(SessionError::NoAuth {
                provider: next.model.provider.to_string(),
                message: format!("No API key for {}/{}", next.model.provider, next.model.id),
            });
        }
        let level = model_selection::level_for_model_switch(
            self.deps.settings.as_ref(),
            Some(&next.model),
            Some(next.thinking_level),
            self.thinking_level(),
        );
        self.apply_model_selection(&next.model, options);
        self.set_thinking_level(level, options);
        self.emit_model_select(&next.model, current.as_ref(), "cycle")
            .await;
        Ok(Some(ModelCycleResult {
            model: next.model,
            thinking_level: self.thinking_level(),
            is_scoped: next.is_scoped,
        }))
    }

    /// Dispatches `model_select` when the selection actually changed.
    async fn emit_model_select(&self, next: &Model, previous: Option<&Model>, source: &str) {
        let same = previous
            .is_some_and(|previous| previous.provider == next.provider && previous.id == next.id);
        if same {
            return;
        }
        let event = crate::extensions::ExtensionEvent::ModelSelect {
            source: match source {
                "cycle" => crate::extensions::ModelSelectSource::Cycle,
                "restore" => crate::extensions::ModelSelectSource::Restore,
                _ => crate::extensions::ModelSelectSource::Set,
            },
        };
        self.dispatch_extension(event).await;
    }

    /// Sets the thinking level, clamping it to what the model supports.
    ///
    /// The clamped level is recorded on the branch only when it actually changed, so a `medium` request on
    /// a model that only accepts `high` records `high` once rather than on every call.
    pub fn set_thinking_level(&self, level: ModelThinkingLevel, options: ModelMutationOptions) {
        let model = self.model();
        let effective = model_selection::clamp_level(model.as_ref(), level);
        let previous = self.thinking_level();
        let changing = effective != previous;
        self.agent
            .set_thinking_level(crate::core::agent_session::hooks::thinking_level_option(
                effective,
            ));
        if options.persist {
            self.deps.settings.set_default_thinking_level(level);
        }
        if changing {
            self.deps.store.append_thinking_level_change(effective);
            self.publish(AgentSessionEvent::ThinkingLevelChanged { level: effective });
            let event = crate::extensions::ExtensionEvent::ThinkingLevelSelect {
                level: dpi_ai::models::thinking_level_name(effective).to_owned(),
            };
            // The original fires this without awaiting (`void this._extensionRunner.emit(…)`), so a slow
            // handler cannot delay a selection change. A session cannot spawn without owning an `Arc` of
            // itself, so the dispatch is handed to the caller's runtime only when one is available; a
            // handler that must run immediately is reached through `emit_now`.
            self.dispatch_thinking_level_select(event);
        }
    }

    /// Dispatches `thinking_level_select` without blocking the selection change.
    fn dispatch_thinking_level_select(&self, event: crate::extensions::ExtensionEvent) {
        // A blocking dispatch is not possible from a synchronous setter, so the pending dispatch is
        // recorded for the next turn's `agent_start` rather than dropped: the original's `void` also
        // allows the handler to run after the setter returns.
        self.shared
            .with(|state| state.pending_extension_events.push(event));
    }

    /// Cycles to the next thinking level, or `None` when the model does not reason.
    pub fn cycle_thinking_level(
        &self,
        options: ModelMutationOptions,
    ) -> Option<ModelThinkingLevel> {
        let model = self.model();
        let next = model_selection::next_thinking_level(model.as_ref(), self.thinking_level())?;
        self.set_thinking_level(next, options);
        Some(next)
    }

    /// Sets the steering mode and remembers it.
    pub fn set_steering_mode(&self, mode: dpi_agent::QueueMode) {
        self.agent.set_steering_mode(mode);
        self.deps.settings.set_steering_mode(mode);
    }

    /// Sets the follow-up mode and remembers it.
    pub fn set_follow_up_mode(&self, mode: dpi_agent::QueueMode) {
        self.agent.set_follow_up_mode(mode);
        self.deps.settings.set_follow_up_mode(mode);
    }

    /// Applies the stored queue modes, which is what a reload does.
    fn sync_queue_modes_from_settings(&self) {
        self.agent
            .set_steering_mode(self.deps.settings.steering_mode());
        self.agent
            .set_follow_up_mode(self.deps.settings.follow_up_mode());
    }

    /// Enables or disables auto-compaction.
    pub fn set_auto_compaction_enabled(&self, enabled: bool) {
        self.deps.settings.set_compaction_enabled(enabled);
    }

    /// Enables or disables auto-retry.
    pub fn set_auto_retry_enabled(&self, enabled: bool) {
        self.deps.settings.set_retry_enabled(enabled);
    }

    /// Records the live selection on the branch, so a resume restores it.
    pub(crate) fn record_selection(&self) {
        let branch = self.deps.store.branch();
        let model = self.model();
        if let Some(model) = &model {
            let is_virtual = self.deps.models.is_virtual(model);
            if let Some((provider, model_id)) = model_selection::selection_to_record(
                model,
                is_virtual,
                &branch,
                self.deps.models.as_ref(),
            ) {
                self.deps.store.append_model_change(&provider, &model_id);
            }
        }
        if let Some(level) =
            model_selection::level_to_record(&branch, self.thinking_level(), model.as_ref())
        {
            self.deps.store.append_thinking_level_change(level);
        }
    }

    /// The model whose limits apply to the conversation, preferring the routed physical model.
    #[must_use]
    pub(crate) fn limits_model(&self) -> Option<Model> {
        self.routed_model()
            .map(|(model, _)| model)
            .or_else(|| self.model())
    }

    /// The model whose limits apply to one assistant message.
    #[must_use]
    pub(crate) fn model_for_message(&self, message: &AssistantMessage) -> Option<Model> {
        let model = self.model()?;
        if self.deps.models.is_virtual(&model) {
            return self
                .deps
                .models
                .get_physical_model(message.provider.as_str(), &message.model);
        }
        (model.provider == message.provider && model.id == message.model).then_some(model)
    }

    /// Resolves the auth a required request needs, `_getRequiredRequestAuth`.
    ///
    /// # Errors
    ///
    /// [`SessionError::NoAuth`] with the login help the provider needs, or
    /// [`SessionError::ModelRuntime`] when the runtime itself failed.
    pub(crate) async fn required_auth(&self, model: &Model) -> Result<ResolvedAuth, SessionError> {
        let result =
            self.deps
                .models
                .auth(model)
                .await
                .map_err(|message| SessionError::ModelRuntime {
                    provider: model.provider.to_string(),
                    message,
                })?;
        if !result.is_empty() {
            return Ok(result);
        }
        let provider = model.provider.to_string();
        if self.deps.models.is_using_oauth(model.provider.as_str()) {
            return Err(SessionError::NoAuth {
                provider: provider.clone(),
                message: format!(
                    "Authentication failed for \"{provider}\". Credentials may have expired or network is unavailable. Run '/login {provider}' to re-authenticate."
                ),
            });
        }
        Err(SessionError::NoAuth {
            provider: provider.clone(),
            message: format!(
                "No API key found for {provider}. Run '/login {provider}' to authenticate."
            ),
        })
    }

    /// Resolves the auth a summarization request needs, `_getSummarizationRequestAuth`.
    ///
    /// Best-effort: when the runtime cannot answer and the caller did not abort, the request goes out with
    /// whatever the stream function resolves itself. That is the original's fallback, and it exists so a
    /// compaction is not refused because a token expired between the main request and the summary.
    pub(crate) async fn summarization_auth(
        &self,
        selected: &Model,
        signal: &CancelToken,
    ) -> SummarizationAuth {
        let (model, level) = self.route_for_summarization(selected, signal).await;
        if let Ok(auth) = self.required_auth(&model).await {
            let headers = auth.live_headers();
            return SummarizationAuth {
                model: apply_auth_base_url(model, &auth),
                api_key: auth.api_key,
                headers: Some(headers),
                env: auth.env,
                thinking_level: level,
            };
        }
        SummarizationAuth {
            model,
            api_key: None,
            headers: None,
            env: None,
            thinking_level: level,
        }
    }

    /// Routes a summarization through a virtual selection, or answers it unchanged.
    async fn route_for_summarization(
        &self,
        selected: &Model,
        signal: &CancelToken,
    ) -> (Model, ModelThinkingLevel) {
        if !self.deps.models.is_virtual(selected) {
            return (selected.clone(), self.thinking_level());
        }
        let request = crate::core::agent_session::seams::ModelRouteRequest {
            model: selected.clone(),
            thinking_level: self.thinking_level(),
            reason: crate::core::agent_session::seams::ModelRouteReason::Direct,
            previous: self.routed_model(),
            failed: None,
            state: None,
            messages: convert_to_llm(&self.agent.messages()),
        };
        match self.deps.models.resolve_model(request, signal).await {
            Ok(route) => (route.model, route.thinking_level),
            // A routing failure uses the selection: a summary against the virtual model fails at the
            // provider with a clearer message than one against nothing.
            Err(_) => (selected.clone(), self.thinking_level()),
        }
    }

    /// The resource snapshot the prompt builder reads.
    pub(crate) fn resource_snapshot(&self) -> crate::core::agent_session::config::ResourceSnapshot {
        crate::core::agent_session::config::ResourceSnapshot {
            system_prompt: self.deps.resources.system_prompt(),
            append_system_prompt: self.deps.resources.append_system_prompt().join("\n\n"),
            skills: {
                let mut skills = self.deps.resources.skills();
                let discovered = self
                    .discovered_skills
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for skill in discovered.iter() {
                    if !skills.iter().any(|existing| existing.name == skill.name) {
                        skills.push(skill.clone());
                    }
                }
                skills
            },
            context_files: self.deps.resources.context_files(),
        }
    }

    // =====================================================================
    // Tools
    // =====================================================================

    /// The names of the tools the model is told about.
    #[must_use]
    pub fn active_tool_names(&self) -> Vec<String> {
        self.registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active_names()
            .to_vec()
    }

    /// The names of the tools other tools may call.
    #[must_use]
    pub fn callable_tool_names(&self) -> Vec<String> {
        self.callable_tools()
            .iter()
            .map(|tool| tool.name().to_owned())
            .collect()
    }

    /// The tools other tools may call through `ctx.execute_tool()`.
    #[must_use]
    pub fn callable_tools(&self) -> Vec<Arc<dyn dpi_agent::AgentTool>> {
        self.registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .callable(&self.filters)
    }

    /// Every configured tool, for a UI's tool list.
    #[must_use]
    pub fn all_tools(&self) -> Vec<crate::core::agent_session::tools::ToolInfo> {
        let registry = self
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        registry
            .definitions()
            .iter()
            .map(|entry| crate::core::agent_session::tools::ToolInfo {
                name: entry.name().to_owned(),
                description: entry.tool.description().to_owned(),
                parameters: entry.tool.parameters().clone(),
                prompt_guidelines: entry.prompt_guidelines.clone(),
                exposure: entry.exposure,
                namespace: entry.namespace.clone(),
                reaches_tools: entry.reaches_tools,
                source: entry.source.label(),
            })
            .collect()
    }

    /// One tool's executable, for a renderer or a nested call.
    #[must_use]
    pub fn tool_definition(&self, name: &str) -> Option<ToolDefinition> {
        self.registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .cloned()
    }

    /// One tool's exposure.
    #[must_use]
    pub fn tool_exposure(&self, name: &str) -> ToolExposure {
        self.registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .exposure(name)
    }

    /// Registers one tool at runtime.
    ///
    /// The original rebuilds its registry through `_refreshToolRegistry` when an extension registers a
    /// tool; a tool that arrives after the session started - an MCP server connecting on
    /// `session_start` - goes in in place, without disturbing the tools already declared. It is
    /// activated when the registry's own rule says a registration activates it (`defaultActive` on a
    /// declarable exposure), which is what makes a newly connected server's tools visible to the model
    /// without the user running `/tools`.
    ///
    /// Returns whether the name was new.
    pub fn register_live_tool(&self, definition: ToolDefinition) -> bool {
        let name = definition.name().to_owned();
        {
            let mut live = self
                .live_definitions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match live
                .iter_mut()
                .find(|existing| existing.name() == name.as_str())
            {
                Some(existing) => *existing = definition.clone(),
                None => live.push(definition.clone()),
            }
        }
        let added = self
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .upsert_definition(definition);
        let activates = self
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .activates_on_registration(&name);
        if activates
            && !self
                .active_tool_names()
                .iter()
                .any(|active| active == &name)
        {
            let mut names = self.active_tool_names();
            names.push(name);
            self.set_active_tools_by_name(&names);
        }
        added
    }

    /// Sets the active tools, rebuilding the prompt.
    ///
    /// A loadout that deactivates a tool of the *restored* one drops that loadout's pending names; one
    /// that only adds tools keeps them. That is what makes "activate tool_search" harmless to an MCP
    /// server that has not connected yet.
    pub fn set_active_tools_by_name(&self, names: &[String]) {
        let previous = self.active_tool_names();
        self.set_active_tools(names);
        let active = self.active_tool_names();
        let removed_restored = self.shared.with(|state| {
            previous.iter().any(|name| {
                !active.iter().any(|active| active == name)
                    && state.restored_tool_names.contains(name)
            })
        });
        if removed_restored {
            self.shared.with(|state| state.pending_tool_names.clear());
        }
    }

    /// Applies a loadout and rebuilds the prompt.
    pub(crate) fn set_active_tools(&self, names: &[String]) {
        let declared = {
            let mut registry = self
                .registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            registry.apply_loadout(names, &self.filters)
        };
        self.shared.with(|state| {
            for tool in &declared {
                state.pending_tool_names.remove(tool.name());
            }
        });
        self.agent.set_tools(declared.clone());
        let declared_names: Vec<String> =
            declared.iter().map(|tool| tool.name().to_owned()).collect();
        self.rebuild_prompt(&declared_names);
    }

    /// Rebuilds the base prompt options from the registry and the resources.
    fn rebuild_prompt(&self, declared: &[String]) {
        let (snippets, guidelines, hidden) = {
            let registry = self
                .registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                registry.prompt_snippets(),
                registry.prompt_guidelines(),
                registry
                    .hidden_declarations()
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>(),
            )
        };
        let snapshot = self.resource_snapshot();
        // The sections are rendered from the same state the base prompt keeps: a tool's snippet and
        // guidelines are inputs to the rules and tool list, so building them from a state that had
        // neither produced a prompt missing every tool bullet.
        let mut options = crate::core::agent_session::config::PromptOptionsState {
            selected_tools: declared.to_vec(),
            hidden_tools: hidden,
            tool_snippets: snippets,
            tool_guidelines: guidelines,
            custom_prompt: snapshot.system_prompt.clone(),
            append_system_prompt: snapshot.append_system_prompt.clone(),
            force_system_prompt: None,
            sections: Vec::new(),
        };
        options.sections = self.deps.prompt_builder.sections(&options, &snapshot);
        *self
            .base_prompt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = options.clone();
        self.shared
            .with(|state| state.base_prompt_options = options);
    }

    /// The base prompt options, for a `before_agent_start` handler to start from.
    #[must_use]
    pub(crate) fn base_prompt_options(
        &self,
    ) -> crate::core::agent_session::config::PromptOptionsState {
        self.shared.with(|state| state.base_prompt_options.clone())
    }

    /// Rebuilds the tool registry from the extension runtime and the built-ins.
    ///
    /// `active` is the loadout to activate, extended with every extension tool that activates on
    /// registration. The original's `includeAllExtensionTools` is that extension, and it is why the caller
    /// passes the initial names rather than a flag.
    pub(crate) fn refresh_tool_registry(&self, active: Option<&mut Vec<String>>) {
        let mut definitions: Vec<ToolDefinition> = Vec::new();
        // The registry is keyed by name in the original (`registerTool` replaces the entry), so the
        // first source to supply a name wins and the later ones are skipped: an extension that
        // re-registers `bash` replaces the built-in rather than appearing twice. Without this the
        // declaration list carried both and the prompt listed the built-in's snippet for a tool the
        // extension had overridden (`ssh.ts` showed `read/edit/write` for the same reason).
        let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for definition in self.deps.extensions.registered_tools() {
            if self.filters.allows(definition.name()) && seen.insert(definition.name().to_owned()) {
                definitions.push(definition);
            }
        }
        for definition in self.deps.builtin_tools.iter() {
            if self.filters.allows(definition.name()) && seen.insert(definition.name().to_owned()) {
                definitions.push(definition.clone());
            }
        }
        // The tools a live extension registered on this session, which the service does not hold.
        for definition in self
            .live_definitions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
        {
            if self.filters.allows(definition.name()) && seen.insert(definition.name().to_owned()) {
                definitions.push(definition.clone());
            }
        }

        let previous_active = self.active_tool_names();
        let activated_before: BTreeSet<String> = {
            let registry = self
                .registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            registry.activated_on_registration().into_iter().collect()
        };
        {
            let mut registry = self
                .registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            registry.replace_definitions(definitions);
        }

        let mut next: Vec<String> = match active {
            Some(names) => names.clone(),
            None => previous_active,
        };
        next.retain(|name| self.filters.allows(name));

        let declarable: Vec<String> = {
            let registry = self
                .registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            registry
                .definitions()
                .iter()
                .filter(|entry| entry.exposure.is_declarable())
                .map(|entry| entry.name().to_owned())
                .collect()
        };
        match self.filters.allowed.as_ref() {
            // A name the allowlist matches is activated even when it is not active by default.
            Some(allowed) => {
                for name in declarable {
                    if allowed(&name) {
                        next.push(name);
                    }
                }
            }
            None => {
                // `includeAllExtensionTools`: the *extension* tools that activate on registration.
                // The built-in tools follow `defaultTools` and `--tools` instead - the requested
                // names already carry them - so adding every activated definition would put
                // read/bash/edit/write back after `defaultTools` or `--no-builtin-tools` removed them.
                let registry = self
                    .registry
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for name in registry.activated_on_registration() {
                    let is_extension = registry.get(&name).is_some_and(|entry| {
                        !matches!(
                            entry.source,
                            crate::core::agent_session::tools::ToolSource::Builtin
                        )
                    });
                    if is_extension && !activated_before.contains(&name) {
                        next.push(name);
                    }
                }
            }
        }

        let pending: Vec<String> = self
            .shared
            .with(|state| state.pending_tool_names.iter().cloned().collect());
        next.extend(pending);
        let mut seen = BTreeSet::new();
        next.retain(|name| seen.insert(name.clone()));
        self.set_active_tools(&next);
    }

    /// Applies the paths an extension offered from `resources_discover`.
    ///
    /// The original hands the returned paths to its loader, which parses them and rebuilds the
    /// prompt's skills list; the port parses the same paths and keeps the result beside the
    /// provider's own resources, so the next request's snapshot sees them. A path that fails to
    /// parse is skipped, which is the original's diagnostic-and-continue rule.
    pub fn apply_discovered_resources(&self, skills: &[String], prompts: &[String]) {
        if !skills.is_empty() {
            let options = crate::core::skills::LoadSkillsOptions {
                cwd: self.deps.cwd.clone(),
                agent_dir: String::new(),
                skill_paths: skills.to_vec(),
                include_defaults: false,
            };
            let loaded = crate::core::skills::load_skills(&options);
            *self
                .discovered_skills
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = loaded
                .skills
                .into_iter()
                .map(|skill| crate::core::agent_session::seams::Skill {
                    name: skill.name,
                    description: skill.description,
                    file_path: skill.file_path,
                    base_dir: skill.base_dir,
                    source_info: Some(skill.source_info),
                })
                .collect();
        }
        // Prompt-template paths are dispatched but not applied yet: the snapshot the prompt builder
        // reads carries skills and context files only, and no measured example offers a prompt path.
        let _ = prompts;
        // The base prompt was built at construction, before this dispatch could offer anything, so
        // the sections have to be rendered again for the discovered skill to reach the first request.
        let active = self.active_tool_names();
        self.rebuild_prompt(&active);
    }

    /// Restores the loadout the transcript declares, `_restoreToolsFromTranscript`.
    ///
    /// Every system message on the branch is replayed, including the ones before a compaction, because a
    /// compaction's own system message is derived from them. A tool the branch never mentioned was
    /// registered after it recorded its loadout, so it is activated like a newly registered one; a
    /// built-in follows `defaultTools` instead.
    pub(crate) fn restore_tools_from_transcript(&self, modifiers: &[String]) {
        self.shared.with(|state| {
            state.pending_tool_names.clear();
            state.restored_tool_names.clear();
        });
        let system_messages: Vec<dpi_ai_core::SystemMessage> = self
            .deps
            .store
            .branch()
            .iter()
            .filter_map(|entry| match entry {
                SessionEntry::Message { message, .. } => message.as_system().cloned(),
                _ => None,
            })
            .collect();
        if system_messages.is_empty() {
            return;
        }
        let llm: Vec<dpi_ai_core::Message> = system_messages
            .iter()
            .cloned()
            .map(dpi_ai_core::Message::System)
            .collect();
        let mentioned: BTreeSet<String> = system_messages
            .iter()
            .flat_map(|message| {
                message
                    .tools_added
                    .iter()
                    .flatten()
                    .map(|tool| tool.name.clone())
                    .chain(
                        message
                            .tools_removed
                            .iter()
                            .flatten()
                            .map(|tool| tool.name.clone()),
                    )
            })
            .collect();
        let recorded: Vec<String> = dpi_ai_core::transcript::get_current_tools(&llm)
            .iter()
            .map(|tool| tool.name.clone())
            .collect();

        let new_tools: Vec<String> = {
            let registry = self
                .registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            registry
                .definitions()
                .iter()
                .filter(|entry| !mentioned.contains(entry.name()))
                .filter(|entry| registry.activates_on_registration(entry.name()))
                .filter(|entry| !self.builtin_tool_names.contains(entry.name()))
                .map(|entry| entry.name().to_owned())
                .collect()
        };
        let mut names = recorded.clone();
        names.extend(new_tools);
        let names = crate::core::agent_session::tools::apply_tool_modifiers(&names, modifiers);
        let restored =
            crate::core::agent_session::tools::apply_tool_modifiers(&recorded, modifiers);

        let pending: BTreeSet<String> = names
            .iter()
            .filter(|name| self.filters.allows(name))
            .cloned()
            .collect();
        let restored: BTreeSet<String> = restored.into_iter().collect();
        self.shared.with(|state| {
            state.pending_tool_names = pending;
            state.restored_tool_names = restored;
        });
        self.set_active_tools(&names);
    }

    // =====================================================================
    // Abort, idle and disposal
    // =====================================================================

    /// Wakes anyone waiting for idle, if the session is idle now.
    pub(crate) fn resolve_idle_wait(&self) {
        if self.is_idle() {
            self.shared.idle.resolve();
        }
    }

    /// Waits until the session is idle.
    pub async fn wait_for_idle(&self) {
        if self.is_idle() {
            return;
        }
        self.shared.idle.register();
        self.shared.idle.wait().await;
    }

    /// Aborts the current operation and waits for the session to become idle.
    ///
    /// Four cancellations, because the original has four: the run (through the agent), the retry sleep,
    /// compaction and branch summarization. `abort` succeeds even when an abort hook fails, which is why
    /// the agent's own `abort` cannot fail here.
    pub async fn abort(&self) {
        let had_run = self.shared.with(|state| state.request_abort());
        // The provider request in flight, which the agent's own token does not reach.
        if let Some(token) = self
            .stream_in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            token.cancel();
        }
        self.abort_retry();
        self.abort_compaction();
        self.abort_branch_summary();
        self.shared.with(|state| {
            if state.is_before_settle {
                state.abort_during_before_settle = true;
            }
        });
        if had_run {
            self.agent.abort();
        }
        self.wait_for_idle().await;
    }

    /// Cancels a retry sleep.
    pub fn abort_retry(&self) {
        self.shared.with(|state| {
            if let Activity::Retrying { sleep, .. } = &state.activity {
                sleep.cancel();
            }
        });
    }

    /// Cancels a compaction.
    pub fn abort_compaction(&self) {
        self.shared.with(|state| {
            if let Some(token) = state.maintenance.manual.take() {
                token.cancel();
            }
            if let Some(token) = state.maintenance.automatic.take() {
                token.cancel();
            }
        });
    }

    /// Cancels a branch summary.
    pub fn abort_branch_summary(&self) {
        self.shared.with(|state| {
            if let Some(token) = state.maintenance.branch_summary.take() {
                token.cancel();
            }
        });
    }

    /// Cancels every running bash command.
    pub fn abort_bash(&self) {
        self.shared.with(|state| {
            for token in state.bash_aborts.drain(..) {
                token.cancel();
            }
        });
    }

    /// Disposes the session: aborts everything, invalidates extension contexts, drops listeners.
    pub fn dispose(&self) {
        self.abort_retry();
        self.abort_compaction();
        self.abort_branch_summary();
        self.abort_bash();
        self.agent.abort();
        self.deps.extensions.invalidate(
            "This extension ctx is stale after session replacement or reload. Do not use a captured dpi or command ctx after ctx.newSession(), ctx.fork(), ctx.switchSession(), or ctx.reload(). For newSession, fork, and switchSession, move post-replacement work into withSession and use the ctx passed to withSession. For reload, do not use the old ctx after await ctx.reload().",
        );
        self.listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        if let Some(warmer) = &self.deps.cache_warmer {
            warmer.set_on_warmed(None);
            warmer.cancel();
        }
    }

    // =====================================================================
    // Session management
    // =====================================================================

    /// Sets the session's display name and publishes the change.
    pub fn set_session_name(&self, name: &str) {
        self.deps.store.append_session_info(name);
        let name = self.deps.store.session_name();
        self.publish(AgentSessionEvent::SessionInfoChanged { name: name.clone() });
        self.shared.with(|state| {
            state
                .pending_extension_events
                .push(crate::extensions::ExtensionEvent::SessionInfoChanged { name });
        });
    }

    /// Reloads settings and resources and rebuilds the runtime.
    ///
    /// Settings are re-read, resources are re-discovered, and the tools newly added by `defaultTools` are
    /// activated. Removed ones stay active: a tool the user disabled during the session must not come back
    /// because they edited an unrelated setting.
    ///
    /// # Errors
    ///
    /// [`SessionError::ReloadWhileBusy`] while a run or a compaction is in flight.
    pub async fn reload(&self) -> Result<(), SessionError> {
        if self.is_streaming() {
            return Err(SessionError::ReloadWhileBusy {
                message: "Wait for the current response to finish before reloading.".to_owned(),
            });
        }
        if self.is_compacting() {
            return Err(SessionError::ReloadWhileBusy {
                message: "Wait for compaction to finish before reloading.".to_owned(),
            });
        }
        let flag_values = self.deps.extensions.flag_values();
        self.deps
            .extensions
            .invalidate("extension contexts are stale after a reload");
        let previous_defaults = self.default_tools();
        if let Err(message) = self.deps.settings.reload() {
            self.deps
                .extensions
                .report_error(ExtensionError::new("<settings>", "reload", message));
        }
        self.sync_queue_modes_from_settings();
        self.deps.resources.reload();
        let added: Vec<String> = self
            .default_tools()
            .into_iter()
            .filter(|name| !previous_defaults.contains(name))
            .collect();
        let active = self.active_tool_names();
        let pending: BTreeSet<String> = active.iter().cloned().collect();
        let restored: BTreeSet<String> = active.iter().cloned().collect();
        self.shared.with(|state| {
            state.pending_tool_names = pending;
            state.restored_tool_names = restored;
        });
        let mut names = active;
        names.extend(added);
        let _ = flag_values;
        self.refresh_tool_registry(Some(&mut names));
        self.deps.extensions.report_unhandled_mcp_servers();
        let event = crate::extensions::ExtensionEvent::ResourcesDiscover {
            cwd: self.deps.cwd.clone(),
            reason: crate::extensions::event::DiscoverReason::Reload,
        };
        self.dispatch_extension(event).await;
        Ok(())
    }

    /// The `defaultTools` setting with the `--tools` modifiers applied.
    fn default_tools(&self) -> Vec<String> {
        if !self.deps.uses_default_tools {
            return Vec::new();
        }
        let base = self.deps.settings.default_tools().unwrap_or_else(|| {
            crate::core::agent_session::tools::DEFAULT_TOOL_NAMES
                .iter()
                .map(|name| (*name).to_owned())
                .collect()
        });
        crate::core::agent_session::tools::apply_tool_modifiers(
            &base,
            &self.deps.default_tool_modifiers,
        )
    }

    // =====================================================================
    // Exports
    // =====================================================================

    /// Exports the session as HTML.
    ///
    /// The theme name is validated against the host's answer, falling back to the configured theme. That
    /// one boolean is the whole of this crate's contact with the theme system, which is why the session
    /// takes a function rather than the registry.
    ///
    /// # Errors
    ///
    /// [`SessionError::ExportUnavailable`] with no writer, and [`SessionError::ExportFailed`] when the
    /// writer refused.
    pub fn export_to_html(
        &self,
        output_path: Option<&str>,
        theme_name: Option<&str>,
    ) -> Result<String, SessionError> {
        let exporter = self
            .deps
            .exporter
            .as_ref()
            .ok_or(SessionError::ExportUnavailable)?;
        let configured = self.deps.settings.theme();
        let chosen = [theme_name.map(str::to_owned), configured]
            .into_iter()
            .flatten()
            .find(|candidate| (self.deps.theme_exists)(candidate));
        // The live agent's system prompt and tools travel with the document, which is what the
        // original's `/export` carries and a file-only export cannot know.
        let state = self.agent.state();
        exporter
            .to_html_with_state(
                self.deps.store.as_ref(),
                chosen.as_deref(),
                output_path,
                Some(&state),
            )
            .map_err(|message| SessionError::ExportFailed { message })
    }

    /// Exports the current branch as JSONL.
    ///
    /// # Errors
    ///
    /// [`SessionError::ExportUnavailable`] with no writer, and [`SessionError::ExportFailed`] when the
    /// writer refused.
    pub fn export_to_jsonl(&self, output_path: Option<&str>) -> Result<String, SessionError> {
        let exporter = self
            .deps
            .exporter
            .as_ref()
            .ok_or(SessionError::ExportUnavailable)?;
        exporter
            .to_jsonl(self.deps.store.as_ref(), output_path)
            .map_err(|message| SessionError::ExportFailed { message })
    }

    /// Asks the model to describe what went wrong, for a bug report.
    ///
    /// # Errors
    ///
    /// [`SessionError::NoModelSelected`] with no model, [`SessionError::ExportUnavailable`] with no
    /// reporter, and [`SessionError::CompactionFailed`] when the request failed.
    pub async fn summarize_for_bug_report(
        &self,
        hint: Option<&str>,
        signal: &CancelToken,
    ) -> Result<String, SessionError> {
        let model = self.model().ok_or(SessionError::NoModelSelected)?;
        let reporter = self
            .deps
            .bug_reporter
            .as_ref()
            .ok_or(SessionError::ExportUnavailable)?;
        let auth = self.summarization_auth(&model, signal).await;
        reporter
            .summarize(&auth, &self.agent.messages(), hint, signal)
            .map_err(|failure| SessionError::CompactionFailed {
                message: failure.message,
            })
    }
}

/// The names a session starts with when the caller names none, `["read", "bash", "edit", "write"]`.
fn default_active_tool_names() -> Vec<String> {
    ["read", "bash", "edit", "write"]
        .iter()
        .map(|name| (*name).to_owned())
        .collect()
}

/// The extension host a session presents to handlers.
///
/// A borrowed struct rather than a stored one: the host's answers change on every event (idle, queue
/// depth), and storing one would serve a stale answer to a handler that asked twice.
pub struct SessionHost<'a> {
    session: &'a SessionCore,
    /// The id, file and model, snapshotted when the host is built.
    ///
    /// The trait answers them by reference and the store answers owned strings, so the copies live
    /// here. A host is built per dispatch, which is exactly the freshness the original's
    /// `ctx.sessionManager.getSessionId()` has: it reads the live manager each time it is asked.
    session_id: String,
    session_file: Option<String>,
    model: Option<(String, String)>,
}

impl<'a> SessionHost<'a> {
    /// The host for a session.
    #[must_use]
    pub fn new(session: &'a SessionCore) -> Self {
        let session_id = session.deps.store.session_id();
        let session_file = session.deps.store.session_file();
        let model = session
            .model()
            .map(|model| (model.provider.as_str().to_owned(), model.id));
        Self {
            session,
            session_id,
            session_file,
            model,
        }
    }
}

impl ExtensionHost for SessionHost<'_> {
    fn mode(&self) -> ExtensionMode {
        self.session.extension_mode()
    }

    fn cwd(&self) -> &str {
        &self.session.deps.cwd
    }

    fn is_idle(&self) -> bool {
        self.session.is_idle()
    }

    fn is_project_trusted(&self) -> bool {
        self.session.deps.settings.is_project_trusted()
    }

    fn abort(&self) {
        self.session.shared.with(SessionState::request_abort);
        self.session.agent.abort();
    }

    fn has_pending_messages(&self) -> bool {
        self.session.pending_message_count() > 0
    }

    fn session_id(&self) -> Option<&str> {
        Some(self.session_id.as_str())
    }

    fn session_file(&self) -> Option<&str> {
        self.session_file.as_deref()
    }

    fn model(&self) -> Option<(&str, &str)> {
        self.model
            .as_ref()
            .map(|(provider, model)| (provider.as_str(), model.as_str()))
    }

    // `system_prompt` and `thinking_level` keep their defaults: the prompt is rendered on demand, so a
    // borrowed answer is not available. A handler that needs it reads the command context's
    // `getSystemPrompt()`, which is where the original puts it too.
}

/// Applies an auth's base URL to a model.
fn apply_auth_base_url(mut model: Model, auth: &ResolvedAuth) -> Model {
    if let Some(base_url) = &auth.base_url {
        model.base_url = base_url.clone();
    }
    model
}

/// A subscription handle; dropping it removes the listener.
pub struct Subscription {
    id: u64,
    listeners: Arc<Mutex<Vec<(u64, Listener)>>>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Ok(mut listeners) = self.listeners.lock() {
            listeners.retain(|(id, _)| *id != self.id);
        }
    }
}
