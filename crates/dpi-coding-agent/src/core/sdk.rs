// Creating a session: `core/sdk.ts`, split into the resolution it decides and the construction it performs.
//
// `createAgentSession` reads like a constructor and is really a decision procedure, in this order:
//
//   1. **Which cwd and agentDir.** `cwd` is the option, else the session manager's, else the caller's
//      process cwd; `agentDir` defaults to [`crate::config::get_agent_dir`]. Both are normalized.
//   2. **Which `auth.json` and `models.json`.** Only when `agentDir` was given explicitly: an SDK caller
//      that passes no `agentDir` gets the runtime's own defaults.
//   3. **Which model**, four steps: the option; else the session's recorded `model_change` *when that
//      provider has credentials*; else `findInitialModel`'s answer; else none. A restored model whose
//      provider has no credentials produces `Could not restore model provider/id` and the search
//      continues, so a resumed session does not silently talk to a provider the user logged out of.
//   4. **Which thinking level**, four steps, and the second is the subtle one: a session with a transcript
//      but *no* `thinking_level_change` entry uses the settings default rather than a level from the
//      transcript, because an older session has no recorded level. Then the per-model override, then the
//      global default, then a clamp to the model's capabilities - and `off` when there is no model.
//   5. **Which tools**, the rule-densest part: `tools` is an allowlist, a mixed list (refused), or a list
//      of only `+name`/`-name` modifiers amending `defaultTools`; `excludeTools` is a pattern list applied
//      last; `noTools` is `all` or `builtin`.
//   6. **What gets recorded**: a new session appends `model_change` (when it has one) then
//      `thinking_level_change`; an existing session appends only a `thinking_level_change` when it has
//      none, so an old session gains the metadata it was missing.
//
// Steps 1-6 are [`resolve_session_options`] and hold the whole of the interesting behaviour. Step 7 - the
// agent and the session - is [`create_agent_session`], which fills in what it resolved.
//
// ## Why the resolution is its own function
//
// It is testable without an agent, a transport or a transcript store, so the oracle compares six decisions
// against the original's recorded ones instead of one screen of state. It is also the shape a second
// caller wants: the RPC server and `apps/p2`'s factory both resolve options for a cwd before they have a
// session.
//
// ## Seams
//
// `core/session-manager.ts` and `core/settings-manager.ts` are being ported beside this module. Each is one
// trait here - [`SessionTargets`] and [`SessionSettings`] - whose `store`/`settings` accessor is how the
// session layer receives the same object through its own [`SessionStore`]/[`SettingsStore`] seam. That
// accessor is the whole trick: the managers implement two traits, and this module never needs a coercion
// from one trait object to another.
//
// `core/model-resolver.ts` is ported as `core::model_resolver::find_initial_model`, which answers over
// its own `FindInitialModelOptions`; the function below is the session's variant over the
// [`ModelCatalog`](crate::core::agent_session::seams::ModelCatalog) seam, and the *ordering* is the rule
// both must keep. `core/cache-warmer.ts` and `core/tools/index.ts` are the host's, so the host supplies
// the session's dependencies (see [`create_agent_session`]).

use std::sync::Arc;

use dpi_ai_core::{Model, ModelThinkingLevel};

use crate::core::agent_session::seams::{ModelCatalog, SessionEntry, SessionStore, SettingsStore};
use crate::core::agent_session::{AgentSession, SessionDependencies};
use crate::core::model_runtime::{ModelRuntime, ProviderComposer};
use crate::defaults::DEFAULT_THINKING_LEVEL;

/// The four built-in tools enabled when `defaultTools` does not change them, `DEFAULT_TOOL_NAMES`.
pub const DEFAULT_TOOL_NAMES: [&str; 4] = ["read", "bash", "edit", "write"];

/// What `createAgentSession` needs from `SessionManager` that agent-session's [`SessionStore`] cannot say.
///
/// Three members, and the accessor is the point: `store` hands the session layer the very same object, so a
/// session and this module never disagree about which transcript they are looking at. The other two are
/// about *where* the session lives, which the session layer never asks.
pub trait SessionTargets: crate::session_cwd::SessionCwdSource + Send + Sync {
    /// The transcript store, as the session layer takes it.
    fn store(&self) -> &Arc<dyn SessionStore>;

    /// `getSessionDir()`: the directory a new session file is written to.
    fn session_dir(&self) -> String;

    /// `isPersisted()`: whether this session is backed by a file at all.
    fn is_persisted(&self) -> bool;
}

/// What `createAgentSession` needs from `SettingsManager` that agent-session's [`SettingsStore`] cannot say.
///
/// Construction-time decisions - which model, which level, which tools - rather than turn-time policy. A
/// manager implements both traits; the session layer only ever sees the other one, through `settings`.
pub trait SessionSettings: Send + Sync {
    /// The configuration store, as the session layer takes it.
    fn settings(&self) -> &Arc<dyn SettingsStore>;

    /// The saved default provider, `getDefaultProvider`.
    fn default_provider(&self) -> Option<String>;

    /// The saved default model id, `getDefaultModel`.
    fn default_model(&self) -> Option<String>;

    /// The default thinking level, `getDefaultThinkingLevel`.
    fn default_thinking_level(&self) -> Option<ModelThinkingLevel>;

    /// The level recorded for one model, `getModelThinkingLevel`.
    fn model_thinking_level(&self, provider: &str, model_id: &str) -> Option<ModelThinkingLevel>;

    /// Every model's recorded level, `getAllModelThinkingLevels`, keyed `provider/model`.
    fn all_model_thinking_levels(&self) -> Vec<(String, ModelThinkingLevel)>;

    /// The `defaultTools` setting, when set, `getDefaultTools`.
    fn default_tools(&self) -> Option<Vec<String>>;

    /// Whether images are stripped from the model's context, `getBlockImages`.
    ///
    /// Read at construction and re-read per conversion by the session, because a mid-session change has to
    /// take effect on the next request.
    fn block_images(&self) -> bool;
}

/// `noTools`: which default tool selection to suppress.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoTools {
    /// Start with no tools at all.
    All,
    /// Disable the built-in read/bash/edit/write, keeping extension and custom tools.
    Builtin,
}

/// One `--models` entry: a model plus the level the user chose for it.
#[derive(Clone, Debug, PartialEq)]
pub struct ScopedModel {
    /// The model.
    pub model: Model,
    /// The level the user chose for it.
    pub thinking_level: Option<ModelThinkingLevel>,
}

/// `CreateAgentSessionOptions`.
///
/// Every member is optional because the original's is, and because the defaults are documented behaviour
/// rather than an accident.
#[derive(Default)]
pub struct CreateAgentSessionOptions {
    /// Working directory for project-local discovery. Default: the session manager's.
    pub cwd: Option<String>,
    /// Global config directory. Default: [`crate::config::get_agent_dir`].
    pub agent_dir: Option<String>,
    /// The model/auth runtime. Defaults to one over `agentDir`'s `auth.json` and `models.json`, built from
    /// `credentials`, `builtin_providers` and `composer`.
    pub model_runtime: Option<Arc<ModelRuntime>>,
    /// The model to use.
    pub model: Option<Model>,
    /// The thinking level.
    pub thinking_level: Option<ModelThinkingLevel>,
    /// Models available for cycling.
    pub scoped_models: Option<Vec<ScopedModel>>,
    /// Suppress the default tool selection.
    pub no_tools: Option<NoTools>,
    /// An allowlist of tool names or patterns, or a list of `+name`/`-name` modifiers.
    pub tools: Option<Vec<String>>,
    /// A denylist of tool names or patterns, applied after `tools`.
    pub exclude_tools: Option<Vec<String>>,
    /// The runtime's credential store, used only when this function builds the runtime.
    pub credentials: Option<Arc<dyn dpi_ai::auth::CredentialStore>>,
    /// The runtime's built-in provider catalog, used only when this function builds the runtime.
    pub builtin_providers: Vec<Arc<dpi_ai::provider_registry::Provider>>,
    /// The runtime's composer, used only when this function builds the runtime.
    pub composer: Option<Arc<dyn ProviderComposer>>,
}

impl std::fmt::Debug for CreateAgentSessionOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CreateAgentSessionOptions")
            .field("cwd", &self.cwd)
            .field("agent_dir", &self.agent_dir)
            .field("model", &self.model.as_ref().map(|model| model.id.clone()))
            .finish_non_exhaustive()
    }
}

/// `CreateAgentSessionResult`.
pub struct CreateAgentSessionResult {
    /// The created session.
    pub session: AgentSession,
    /// The extensions result, which the interactive mode uses to set up its context.
    pub extensions: crate::core::agent_session_services::LoadExtensionsResult,
    /// Why the session started on a different model than the one it was saved with.
    pub model_fallback_message: Option<String>,
}

impl std::fmt::Debug for CreateAgentSessionResult {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CreateAgentSessionResult")
            .field("model_fallback_message", &self.model_fallback_message)
            .finish_non_exhaustive()
    }
}

/// The values steps 1-6 decide.
#[derive(Debug, PartialEq)]
pub struct ResolvedSessionOptions {
    /// The normalized working directory.
    pub cwd: String,
    /// The normalized global config directory.
    pub agent_dir: String,
    /// The model to start on.
    pub model: Option<Model>,
    /// The thinking level, already clamped to the model.
    pub thinking_level: ModelThinkingLevel,
    /// Why the model differs from the one the session recorded.
    pub model_fallback_message: Option<String>,
    /// The tool names the session starts with, after the allowlist and the denylist.
    pub initial_active_tool_names: Vec<String>,
    /// Whether the initial tools follow `defaultTools`, so a later settings change re-derives them.
    pub uses_default_tools: bool,
    /// The `+name`/`-name` entries to re-apply when the default selection changes.
    pub default_tool_modifiers: Vec<String>,
    /// The names the session may expose, when restricted.
    pub allowed_tool_names: Option<Vec<String>>,
    /// The names to hide.
    pub excluded_tool_names: Option<Vec<String>>,
    /// Whether images are stripped from the model's context at conversion time.
    pub block_images: bool,
    /// The metadata entries to append, in order.
    pub transcript_entries: Vec<PendingEntry>,
}

/// One metadata entry a session records.
///
/// A tagged enum rather than a tuple: the two entries are applied by methods with different arguments, and a
/// caller that swapped `provider` and `model_id` would compile with the wrong one silently.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingEntry {
    /// `appendModelChange(provider, modelId)`.
    ModelChange {
        /// The provider.
        provider: String,
        /// The model id.
        model_id: String,
    },
    /// `appendThinkingLevelChange(level)`.
    ThinkingLevelChange {
        /// The level.
        level: ModelThinkingLevel,
    },
}

/// `isToolModifier`: whether an entry is `+name` or `-name`.
#[must_use]
pub fn is_tool_modifier(entry: &str) -> bool {
    entry.starts_with('+') || entry.starts_with('-')
}

/// `getToolListError`: why a tool list is invalid, or `None`.
///
/// A list is either an allowlist of plain names and patterns, or a list of *only* exact `+name`/`-name`
/// entries. Mixing them is an error rather than a guess: `["read", "+grep"]` could mean "read and grep" or
/// "the defaults plus grep", and the two give different tool sets.
#[must_use]
pub fn get_tool_list_error(entries: &[String]) -> Option<String> {
    let modifiers: Vec<&String> = entries
        .iter()
        .filter(|entry| is_tool_modifier(entry))
        .collect();
    if modifiers.is_empty() {
        return None;
    }
    if modifiers.len() < entries.len() {
        return Some("tool names cannot be mixed with +name or -name entries".to_owned());
    }
    modifiers
        .iter()
        .find(|entry| entry.contains('*'))
        .map(|pattern| {
            format!("+name and -name entries take exact tool names, not patterns: {pattern}")
        })
}

/// `applyToolModifiers`: `+name` adds and `-name` removes, in list order.
///
/// Order matters: `["+a", "-a"]` ends with `a` absent and `["-a", "+a"]` with it present, so this is a fold
/// over the list and not a set operation.
#[must_use]
pub fn apply_tool_modifiers(base: &[String], entries: &[String]) -> Vec<String> {
    let mut tools: Vec<String> = base.to_vec();
    for entry in entries {
        if !is_tool_modifier(entry) {
            continue;
        }
        let name = &entry[1..];
        let index = tools.iter().position(|tool| tool == name);
        match (entry.starts_with('+'), index) {
            // `+` adds only when absent and when it names something: `+` alone names no tool.
            (true, None) if !name.is_empty() => tools.push(name.to_owned()),
            (false, Some(index)) => {
                tools.remove(index);
            }
            _ => {}
        }
    }
    tools
}

/// `findInitialModel`'s answer.
#[derive(Debug)]
pub struct InitialModel {
    /// The model, or `None` when nothing is usable.
    pub model: Option<Model>,
    /// The level that goes with it.
    pub thinking_level: ModelThinkingLevel,
}

/// `findInitialModel`: the settings default, then a known provider's preferred model, then the first
/// available.
///
/// The middle step is a fixed table of one preferred model per provider, so a user who configured a
/// provider gets its flagship rather than whatever the catalog happens to list first. A provider not in the
/// table falls through to "first available", which is not a failure.
#[must_use]
pub fn find_initial_model(
    runtime: &dyn ModelCatalog,
    default_provider: Option<&str>,
    default_model_id: Option<&str>,
    default_thinking_level: Option<ModelThinkingLevel>,
    model_thinking_levels: &[(String, ModelThinkingLevel)],
    scoped_models: &[ScopedModel],
    is_continuing: bool,
) -> InitialModel {
    // 1. The first scoped model, unless this is a resume: a resume keeps the session's model, because the
    //    user is coming back to a conversation rather than starting one.
    if let (Some(scoped), false) = (scoped_models.first(), is_continuing) {
        let key = format!("{}/{}", scoped.model.provider.as_str(), scoped.model.id);
        let per_model = model_thinking_levels
            .iter()
            .find(|(candidate, _)| *candidate == key)
            .map(|(_, level)| *level);
        return InitialModel {
            model: Some(scoped.model.clone()),
            thinking_level: scoped
                .thinking_level
                .or(per_model)
                .or(default_thinking_level)
                .unwrap_or(DEFAULT_THINKING_LEVEL),
        };
    }
    // 2. The saved default, when it exists and its provider has credentials.
    if let (Some(provider), Some(model_id)) = (default_provider, default_model_id)
        && let Some(found) = runtime.get_model(provider, model_id)
        && runtime.has_configured_auth(found.provider.as_str())
    {
        let key = format!("{provider}/{model_id}");
        let per_model = model_thinking_levels
            .iter()
            .find(|(candidate, _)| *candidate == key)
            .map(|(_, level)| *level);
        return InitialModel {
            thinking_level: per_model
                .or(default_thinking_level)
                .unwrap_or(DEFAULT_THINKING_LEVEL),
            model: Some(found),
        };
    }
    // 3. The first available model, preferring the *table order*: the original loops over
    //    `defaultModelPerProvider`'s keys and takes the first entry that is both in the table and available,
    //    so the table's order decides between two configured providers, not the catalog's. Iterating the
    //    available list instead would make the answer depend on the catalog's order.
    let available = runtime.available_models();
    for (provider, default_id) in PREFERRED_DEFAULTS {
        if let Some(found) = available
            .iter()
            .find(|model| model.provider.as_str() == provider && model.id.as_str() == default_id)
        {
            return InitialModel {
                model: Some(found.clone()),
                thinking_level: DEFAULT_THINKING_LEVEL,
            };
        }
    }
    // Then the first available, whatever it is.
    if let Some(model) = available.first() {
        return InitialModel {
            model: Some(model.clone()),
            thinking_level: DEFAULT_THINKING_LEVEL,
        };
    }
    // 4. Nothing available.
    InitialModel {
        model: None,
        thinking_level: DEFAULT_THINKING_LEVEL,
    }
}

/// `defaultModelPerProvider`: the preferred model id per provider, in the table's order.
///
/// A slice rather than a map because the order is behaviour: [`find_initial_model`] walks it and takes the
/// first entry that is available, so this order - not the catalog's - decides between two configured
/// providers. The entries are `model-resolver.ts`'s verbatim.
pub const PREFERRED_DEFAULTS: [(&str, &str); 42] = [
    ("amazon-bedrock", "us.anthropic.claude-opus-5-5"),
    ("ant-ling", "Ling-3.1-flash"),
    ("anthropic", "claude-opus-5-5"),
    ("openai", "gpt-6.2-sol"),
    ("azure", "gpt-6.2-sol"),
    ("openai-codex", "gpt-6.2-sol"),
    ("radius", "balanced"),
    ("nvidia", "nvidia/nemotron-3.5-super-vl-120b-a12b"),
    ("deepseek", "deepseek-v4-pro"),
    ("google", "gemini-4-argon"),
    ("google-vertex", "gemini-4-argon"),
    ("github-copilot", "gpt-6.1-sol"),
    ("openrouter", "moonshotai/kimi-k2.7-code"),
    ("vercel-ai-gateway", "zai/glm-5.3"),
    ("xai", "grok-4.7"),
    ("groq", "openai/gpt-oss-120b"),
    ("cerebras", "gpt-oss-120b"),
    ("zai", "glm-5.3"),
    ("zai-coding-cn", "glm-5.3"),
    ("mistral", "mistral-medium-latest"),
    ("minimax", "MiniMax-M3"),
    ("minimax-cn", "MiniMax-M3"),
    ("moonshotai", "kimi-k2.7-code"),
    ("moonshotai-cn", "kimi-k2.7-code"),
    ("huggingface", "moonshotai/Kimi-K2.7-Code"),
    ("fireworks", "accounts/fireworks/models/kimi-k3"),
    ("together", "moonshotai/Kimi-K3"),
    ("baseten", "zai-org/GLM-5.3"),
    ("opencode", "kimi-k2.7-code"),
    ("opencode-go", "kimi-k3.1-pro"),
    ("kimi-coding", "kimi-for-coding"),
    ("meta", "muse-spark-1.3"),
    ("cloudflare-workers-ai", "@cf/zai-org/glm-5.3"),
    ("cloudflare-ai-gateway", "workers-ai/@cf/zai-org/glm-5.3"),
    ("qwen-token-plan", "qwen3.8-max"),
    ("qwen-token-plan-cn", "qwen3.8-max"),
    ("qwen-token-plan-individual", "qwen3.8-max"),
    ("qwen-token-plan-individual-cn", "qwen3.8-max"),
    ("xiaomi", "mimo-v2.6-pro"),
    ("xiaomi-token-plan-cn", "mimo-v2.6-pro"),
    ("xiaomi-token-plan-ams", "mimo-v2.6-pro"),
    ("xiaomi-token-plan-sgp", "mimo-v2.6-pro"),
];

/// `defaultModelPerProvider`'s answer for one provider, when it names one.
///
/// A provider absent from the table is not an error; it means "the first available model is fine".
#[must_use]
pub fn preferred_default(provider: &str) -> Option<&'static str> {
    PREFERRED_DEFAULTS
        .iter()
        .find(|(candidate, _)| *candidate == provider)
        .map(|(_, model_id)| *model_id)
}

/// `formatNoModelsAvailableMessage`, for a docs directory.
///
/// A parameter because [`crate::config::get_docs_path`] takes one: the crate does not know where it was
/// installed.
#[must_use]
pub fn no_models_available_message(docs_dir: &str) -> String {
    crate::core::auth_guidance::format_no_models_available_message(docs_dir)
}

/// `getBranchSelection`: the model selection a session branch records.
///
/// One subtlety, stated in the original: a **virtual** `model_change` holds until the next `model_change`,
/// because the assistant messages below it name the *physical* models it routed to. A physical change does
/// not hold - the latest response wins - so a user who switched from opus to sonnet and sent a message is
/// recorded as sonnet even though the `model_change` says opus.
#[must_use]
pub fn branch_selection(
    branch: &[SessionEntry],
    get_model: impl Fn(&str, &str) -> Option<Model>,
) -> Option<(String, String)> {
    for (index, entry) in branch.iter().enumerate().rev() {
        match entry {
            SessionEntry::ModelChange {
                provider, model_id, ..
            } => return Some((provider.clone(), model_id.clone())),
            SessionEntry::Message { message, .. } => {
                let dpi_agent::AgentMessage::Llm(dpi_ai_core::message::Message::Assistant(
                    assistant,
                )) = message
                else {
                    continue;
                };
                let response = (
                    assistant.provider.as_str().to_owned(),
                    assistant.model.clone(),
                );
                // `findLastModelChange(branch, index)`: the change above this response decides whether the
                // user's selection was a virtual model.
                let change = branch[..index].iter().rev().find_map(|entry| match entry {
                    SessionEntry::ModelChange {
                        provider, model_id, ..
                    } => Some((provider.clone(), model_id.clone())),
                    _ => None,
                });
                let virtual_selection = change.as_ref().is_some_and(|(provider, model_id)| {
                    get_model(provider, model_id).is_some_and(|model| {
                        model.api.as_str() == crate::core::model_runtime::VIRTUAL_MODEL_API
                    })
                });
                return if virtual_selection {
                    change
                } else {
                    Some(response)
                };
            }
            _ => {}
        }
    }
    None
}

/// Steps 1-6: resolve every option against the services.
///
/// Nothing here constructs an agent, a session or a tool, which is why the oracle can compare the whole
/// decision against the original's recorded answers.
pub async fn resolve_session_options(
    options: &CreateAgentSessionOptions,
    session_manager: &dyn SessionTargets,
    settings_manager: &dyn SessionSettings,
    model_runtime: &dyn ModelCatalog,
) -> Result<ResolvedSessionOptions, String> {
    let store = session_manager.store().clone();
    // Step 1.
    let cwd_input = options.cwd.clone().unwrap_or_else(|| store.cwd());
    let cwd = crate::utils::paths::resolve_path(
        &cwd_input,
        "",
        &crate::utils::paths::PathInputOptions::default(),
    );
    let agent_dir = match &options.agent_dir {
        Some(agent_dir) => crate::utils::paths::resolve_path(
            agent_dir,
            "",
            &crate::utils::paths::PathInputOptions::default(),
        ),
        None => crate::config::get_agent_dir(&crate::config::PackageInfo::defaults()),
    };

    // The existing-session state steps 3 and 4 read.
    let projection = store.projection();
    let has_existing_session = !projection.messages.is_empty();
    let branch = store.branch();
    let has_thinking_entry = branch
        .iter()
        .any(|entry| entry.kind() == "thinking_level_change");

    // Step 3.
    let mut model = options.model.clone();
    let mut model_fallback_message: Option<String> = None;
    let session_model = branch_selection(&branch, |provider, model_id| {
        model_runtime.get_model(provider, model_id)
    });
    if model.is_none()
        && has_existing_session
        && let Some((provider, model_id)) = &session_model
    {
        let restored = model_runtime.get_model(provider, model_id);
        if let Some(restored) = &restored
            && model_runtime.has_configured_auth(restored.provider.as_str())
        {
            model = Some(restored.clone());
        }
        if model.is_none() {
            model_fallback_message = Some(format!("Could not restore model {provider}/{model_id}"));
        }
    }
    if model.is_none() {
        let initial = find_initial_model(
            model_runtime,
            settings_manager.default_provider().as_deref(),
            settings_manager.default_model().as_deref(),
            settings_manager.default_thinking_level(),
            &settings_manager.all_model_thinking_levels(),
            &[],
            has_existing_session,
        );
        model = initial.model;
        match (&model, &model_fallback_message) {
            (None, _) => {
                model_fallback_message = Some(no_models_available_message(
                    &crate::config::get_docs_path(&crate::config::get_package_dir("")),
                ));
            }
            (Some(model), Some(message)) => {
                // The original appends the model it settled on, so a reader of "Could not restore model
                // x/y" also learns what the session used instead.
                model_fallback_message = Some(format!(
                    "{message}. Using {}/{}",
                    model.provider.as_str(),
                    model.id
                ));
            }
            (Some(_), None) => {}
        }
    }

    // Step 4.
    let mut thinking_level = options.thinking_level;
    if thinking_level.is_none() && has_existing_session {
        thinking_level = Some(if has_thinking_entry {
            branch
                .iter()
                .rev()
                .find_map(|entry| match entry {
                    SessionEntry::ThinkingLevelChange { level, .. } => Some(*level),
                    _ => None,
                })
                .unwrap_or(DEFAULT_THINKING_LEVEL)
        } else {
            settings_manager
                .default_thinking_level()
                .unwrap_or(DEFAULT_THINKING_LEVEL)
        });
    }
    if thinking_level.is_none()
        && let Some(model) = &model
        && let Some(per_model) =
            settings_manager.model_thinking_level(model.provider.as_str(), &model.id)
    {
        thinking_level = Some(per_model);
    }
    if thinking_level.is_none() {
        thinking_level = Some(
            settings_manager
                .default_thinking_level()
                .unwrap_or(DEFAULT_THINKING_LEVEL),
        );
    }
    // The clamp, and the no-model case: with nothing to talk to there is nothing to reason about, so the
    // level is `off` rather than one the absent model might not support.
    let thinking_level = match &model {
        Some(model) => dpi_ai::models::clamp_thinking_level(
            model,
            thinking_level.unwrap_or(DEFAULT_THINKING_LEVEL),
        ),
        None => ModelThinkingLevel::Off,
    };

    // Step 5.
    if let Some(tools) = &options.tools
        && let Some(error) = get_tool_list_error(tools)
    {
        return Err(format!("Invalid tools option: {error}"));
    }
    let default_tool_names: Vec<String> = match options.no_tools {
        Some(_) => Vec::new(),
        None => settings_manager.default_tools().unwrap_or_else(|| {
            DEFAULT_TOOL_NAMES
                .iter()
                .map(|name| (*name).to_owned())
                .collect()
        }),
    };
    // A `tools` list of only modifiers amends the default selection rather than replacing it, which is the
    // rule the `defaultTools` setting follows too.
    let tool_modifiers = options
        .tools
        .as_ref()
        .filter(|tools| tools.iter().any(|entry| is_tool_modifier(entry)))
        .cloned();
    let selected_tool_names = match &tool_modifiers {
        Some(modifiers) => Some(apply_tool_modifiers(&default_tool_names, modifiers)),
        None => options.tools.clone(),
    };
    let allowed_tool_names = match &tool_modifiers {
        Some(_) => match options.no_tools {
            // With modifiers and `noTools: "all"` the *amended* default is the allowlist: nothing else may
            // be turned on later.
            Some(NoTools::All) => selected_tool_names.clone(),
            _ => None,
        },
        None => match &options.tools {
            Some(tools) => Some(tools.clone()),
            None => match options.no_tools {
                Some(NoTools::All) => Some(Vec::new()),
                _ => None,
            },
        },
    };
    let excluded_tool_names = options.exclude_tools.clone();
    let excluded = excluded_tool_names
        .as_ref()
        .map(|entries| crate::mcp_servers::create_tool_name_matcher(entries));
    let initial_active_tool_names: Vec<String> = selected_tool_names
        .unwrap_or_else(|| default_tool_names.clone())
        .into_iter()
        .filter(|name| {
            !excluded
                .as_ref()
                .is_some_and(|is_excluded| is_excluded(name))
        })
        .collect();

    // Step 6.
    let mut transcript_entries = Vec::new();
    if has_existing_session {
        // An older session that predates `thinking_level_change` gains the metadata it was missing.
        if !has_thinking_entry {
            transcript_entries.push(PendingEntry::ThinkingLevelChange {
                level: thinking_level,
            });
        }
    } else {
        if let Some(model) = &model {
            transcript_entries.push(PendingEntry::ModelChange {
                provider: model.provider.as_str().to_owned(),
                model_id: model.id.clone(),
            });
        }
        transcript_entries.push(PendingEntry::ThinkingLevelChange {
            level: thinking_level,
        });
    }

    Ok(ResolvedSessionOptions {
        cwd,
        agent_dir,
        model,
        thinking_level,
        model_fallback_message,
        initial_active_tool_names,
        // `(tools === undefined || toolModifiers !== undefined) && !noTools`: the initial tools follow the
        // default selection exactly when the caller did not replace it.
        uses_default_tools: (options.tools.is_none() || tool_modifiers.is_some())
            && options.no_tools.is_none(),
        default_tool_modifiers: tool_modifiers.unwrap_or_default(),
        allowed_tool_names,
        excluded_tool_names,
        block_images: settings_manager.block_images(),
        transcript_entries,
    })
}

/// Builds the runtime step 2 describes, from the options' own pieces.
///
/// `authPath`/`modelsPath` are passed only when `agentDir` was given explicitly, which is the original's
/// condition: without it the runtime uses its own defaults rather than a path derived from a directory this
/// function guessed.
fn build_runtime(options: &CreateAgentSessionOptions, agent_dir: &str) -> ModelRuntime {
    let (auth_path, models_path) = match &options.agent_dir {
        Some(_) => (
            Some(format!("{agent_dir}/auth.json")),
            Some(Some(format!("{agent_dir}/models.json"))),
        ),
        None => (None, None),
    };
    ModelRuntime::build(
        crate::core::model_runtime::ModelRuntimeOptions {
            credentials: options.credentials.clone(),
            auth_path,
            models_path,
            allow_model_network: false,
            refresh_on_create: true,
            ..Default::default()
        },
        agent_dir,
        options.builtin_providers.clone(),
        options
            .composer
            .clone()
            .unwrap_or_else(|| Arc::new(crate::core::model_runtime::PassthroughComposer)),
    )
}

/// `createAgentSession`: resolve the options, record the metadata, then build the session.
///
/// The session's own dependencies - the compaction implementation, the built-in tool definitions and the
/// system-prompt builder - are the host's, because they come from modules this crate does not port. They
/// arrive as [`SessionDependencies`], and this function fills in the members it resolved plus the two
/// stores, so a host supplies only what only it can.
///
/// The two stores are set from the traits the caller passed rather than from the host's values, so the
/// session, the resolution and the caller cannot disagree about which transcript and which settings they
/// are looking at.
pub async fn create_agent_session(
    options: CreateAgentSessionOptions,
    session_manager: Arc<dyn SessionTargets>,
    settings_manager: Arc<dyn SessionSettings>,
    mut host: SessionDependencies,
) -> Result<CreateAgentSessionResult, String> {
    let runtime = match &options.model_runtime {
        Some(runtime) => Arc::clone(runtime),
        None => {
            let agent_dir = match &options.agent_dir {
                Some(agent_dir) => crate::utils::paths::resolve_path(
                    agent_dir,
                    "",
                    &crate::utils::paths::PathInputOptions::default(),
                ),
                None => crate::config::get_agent_dir(&crate::config::PackageInfo::defaults()),
            };
            Arc::new(build_runtime(&options, &agent_dir))
        }
    };
    let resolved = resolve_session_options(
        &options,
        session_manager.as_ref(),
        settings_manager.as_ref(),
        &ModelCatalogOf(Arc::clone(&runtime)),
    )
    .await?;

    // Step 6 before step 7: these entries are what a resume reads, so they are written even though the
    // session about to be built carries the same values. The order is observable in the file.
    let store = Arc::clone(session_manager.store());
    for entry in &resolved.transcript_entries {
        match entry {
            PendingEntry::ModelChange { provider, model_id } => {
                store.append_model_change(provider, model_id);
            }
            PendingEntry::ThinkingLevelChange { level } => {
                store.append_thinking_level_change(*level);
            }
        }
    }

    // The two stores come from the traits; the rest is the host's.
    host.store = Arc::clone(&store);
    host.settings = Arc::clone(settings_manager.settings());
    host.models = Arc::new(ModelCatalogOf(Arc::clone(&runtime)));
    host.cwd = resolved.cwd.clone();
    host.scoped_models = options
        .scoped_models
        .unwrap_or_default()
        .into_iter()
        .map(|scoped| crate::core::agent_session::seams::ScopedModel {
            model: scoped.model,
            thinking_level: scoped.thinking_level,
        })
        .collect();
    host.initial_active_tool_names = Some(resolved.initial_active_tool_names.clone());
    host.uses_default_tools = resolved.uses_default_tools;
    host.default_tool_modifiers = resolved.default_tool_modifiers.clone();
    host.allowed_tool_names = resolved.allowed_tool_names.clone();
    host.excluded_tool_names = resolved.excluded_tool_names.clone();

    let agent_options = dpi_agent::AgentOptions {
        initial_state: dpi_agent::AgentInitialState {
            // Empty, like the original: the session rebuilds the prompt from its builder on the first turn,
            // and seeding it here would send a prompt the builder never saw.
            system_prompt: Some(String::new()),
            model: resolved.model.clone(),
            thinking_level: thinking_level_of(resolved.thinking_level),
            tools: Vec::new(),
            messages: store.projection().messages,
        },
        session_id: Some(store.session_id()),
        ..Default::default()
    };
    let session = AgentSession::create(host, agent_options);
    Ok(CreateAgentSessionResult {
        session,
        extensions: crate::core::agent_session_services::LoadExtensionsResult::default(),
        model_fallback_message: resolved.model_fallback_message,
    })
}

/// A [`ModelCatalog`] over a [`ModelRuntime`], so the session sees the runtime it was created with.
///
/// A wrapper rather than an `impl` on the runtime because both traits name `check_auth` with different
/// arguments, and an inherent method that shadows a trait method is a trap: calling it on the runtime
/// directly resolves to the inherent one, so a reader would have to know which is which.
pub struct ModelCatalogOf(pub Arc<ModelRuntime>);

#[async_trait::async_trait]
impl ModelCatalog for ModelCatalogOf {
    fn get_model(&self, provider: &str, model_id: &str) -> Option<Model> {
        ModelRuntime::get_model(&self.0, provider, model_id)
    }

    fn get_physical_model(&self, provider: &str, model_id: &str) -> Option<Model> {
        ModelRuntime::get_physical_model(&self.0, provider, model_id)
    }

    fn available_models(&self) -> Vec<Model> {
        self.0.get_available_snapshot()
    }

    fn has_configured_auth(&self, provider: &str) -> bool {
        ModelRuntime::has_configured_auth(&self.0, provider)
    }

    fn is_using_oauth(&self, provider: &str) -> bool {
        ModelRuntime::is_using_oauth(&self.0, provider)
    }

    fn is_using_subscription(&self, provider: &str) -> bool {
        ModelRuntime::is_using_subscription(&self.0, provider)
    }

    async fn auth(
        &self,
        model: &Model,
    ) -> Result<crate::core::agent_session::seams::ResolvedAuth, String> {
        let resolution = ModelRuntime::get_auth(
            &self.0,
            dpi_ai::auth::AuthTarget::Model(&dpi_ai_core::AnyModel::Chat(model.clone())),
            dpi_ai::auth::AuthResolutionOverrides::default(),
        )
        .await
        .map_err(|error| error.message)?
        .ok_or_else(|| format!("Provider is not configured: {}", model.provider.as_str()))?;
        Ok(crate::core::agent_session::seams::ResolvedAuth {
            api_key: resolution.auth.api_key.clone(),
            headers: resolution.auth.headers.as_ref().map(|headers| {
                headers
                    .iter()
                    .map(|(name, value)| (name.to_owned(), value.clone()))
                    .collect()
            }),
            base_url: resolution.auth.base_url.clone(),
            env: resolution.env.as_ref().map(|env| {
                env.iter()
                    .map(|(name, value)| (name.to_owned(), value.clone()))
                    .collect()
            }),
        })
    }

    async fn check_auth(&self, provider: &str) -> bool {
        ModelRuntime::check_auth(&self.0, provider).await.is_some()
    }

    async fn resolve_model(
        &self,
        request: crate::core::agent_session::seams::ModelRouteRequest,
        _signal: &dpi_ai_core::CancelToken,
    ) -> Result<crate::core::agent_session::seams::ModelRoute, String> {
        let route = ModelRuntime::resolve_model(
            &self.0,
            &request.model,
            &request.messages,
            request.reason,
            request.thinking_level,
            None,
        )
        .await?;
        Ok(crate::core::agent_session::seams::ModelRoute {
            model: route.model,
            thinking_level: route.thinking_level,
            state: route.state,
        })
    }

    fn is_virtual(&self, model: &Model) -> bool {
        crate::core::model_runtime::is_virtual_model(&dpi_ai_core::AnyModel::Chat(model.clone()))
    }
}

/// A model-level thinking level as the agent's request level.
///
/// `ModelThinkingLevel` carries `off` and the agent's `ThinkingLevel` does not: "off" is the *absence* of a
/// reasoning level, which is why this answers `Option` rather than inventing a value.
#[must_use]
pub fn thinking_level_of(level: ModelThinkingLevel) -> Option<dpi_ai_core::ThinkingLevel> {
    match level {
        ModelThinkingLevel::Off => None,
        ModelThinkingLevel::Minimal => Some(dpi_ai_core::ThinkingLevel::Minimal),
        ModelThinkingLevel::Low => Some(dpi_ai_core::ThinkingLevel::Low),
        ModelThinkingLevel::Medium => Some(dpi_ai_core::ThinkingLevel::Medium),
        ModelThinkingLevel::High => Some(dpi_ai_core::ThinkingLevel::High),
        ModelThinkingLevel::Xhigh => Some(dpi_ai_core::ThinkingLevel::Xhigh),
        ModelThinkingLevel::Max => Some(dpi_ai_core::ThinkingLevel::Max),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|entry| (*entry).to_owned()).collect()
    }

    /// Measured: a mixed list is refused rather than guessed.
    #[test]
    fn a_mixed_tool_list_is_an_error() {
        assert_eq!(
            get_tool_list_error(&names(&["read", "+grep"])),
            Some("tool names cannot be mixed with +name or -name entries".to_owned())
        );
        assert_eq!(get_tool_list_error(&names(&["read", "grep"])), None);
    }

    /// Measured: a modifier takes an exact name, so a pattern is refused with the entry named.
    #[test]
    fn a_modifier_pattern_is_refused() {
        assert_eq!(
            get_tool_list_error(&names(&["+re*"])),
            Some("+name and -name entries take exact tool names, not patterns: +re*".to_owned())
        );
        assert_eq!(get_tool_list_error(&names(&["+grep", "-bash"])), None);
    }

    /// Order matters: `+a` then `-a` leaves `a` absent; the reverse leaves it present.
    #[test]
    fn modifiers_apply_in_order() {
        let base = names(&["read", "bash"]);
        assert_eq!(
            apply_tool_modifiers(&base, &names(&["+grep", "-bash"])),
            names(&["read", "grep"])
        );
        assert_eq!(
            apply_tool_modifiers(&names(&[]), &names(&["+a", "-a"])),
            names(&[])
        );
        assert_eq!(
            apply_tool_modifiers(&names(&[]), &names(&["-a", "+a"])),
            names(&["a"])
        );
        // `+` alone names nothing, so it adds nothing.
        assert_eq!(
            apply_tool_modifiers(&names(&[]), &names(&["+"])),
            names(&[])
        );
        // Adding a tool that is already there does not duplicate it.
        assert_eq!(
            apply_tool_modifiers(&names(&["read"]), &names(&["+read"])),
            names(&["read"])
        );
    }

    /// The preferred-model table is the original's, verbatim, for the providers it names.
    #[test]
    fn the_preferred_defaults_are_the_originals() {
        assert_eq!(preferred_default("anthropic"), Some("claude-opus-5-5"));
        assert_eq!(preferred_default("radius"), Some("balanced"));
        assert_eq!(
            preferred_default("openrouter"),
            Some("moonshotai/kimi-k2.7-code")
        );
        assert_eq!(preferred_default("some-local-thing"), None);
    }

    #[test]
    fn a_thinking_level_maps_and_off_is_absent() {
        assert_eq!(thinking_level_of(ModelThinkingLevel::Off), None);
        assert_eq!(
            thinking_level_of(ModelThinkingLevel::High),
            Some(dpi_ai_core::ThinkingLevel::High)
        );
    }
}
