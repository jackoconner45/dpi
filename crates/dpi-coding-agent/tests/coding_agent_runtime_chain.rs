// The composition chain, against the recorded oracle: `core/sdk.ts`, `core/agent-session-services.ts`,
// `core/model-resolver.ts`'s `findInitialModel`, and the tool-list rules.
//
// The fixture is generated from the real TypeScript by
// `node tools/gen-golden.mjs coding_agent_runtime_chain`, so every expected value in it - a chosen model, a
// clamped level, a tool list, a diagnostic, the text of a refusal - came from the implementation being
// ported rather than from a reading of it.
//
// ## What is compared
//
// The decisions: which model, which level, which tool names, which metadata entries, which message. Not the
// machinery: no agent runs, no request is built, no provider is called. That is the split the module makes
// too - [`resolve_session_options`] is the decision and `create_agent_session` is the wiring - and it is why
// the oracle compares thirteen option shapes instead of one end-to-end turn.
//
// The metadata entries are the one part of `create_agent_session` this file replays: it appends the resolved
// entries to the store itself, in order, which is exactly what the function does. So the branch an assertion
// reads is the branch the port would write.
//
// ## The doubles
//
// `TestTargets` is a session manager and `TestSettings` a settings manager, each implementing two traits: its
// own (`SessionTargets`/`SessionSettings`) and the session layer's (`SessionStore`/`SettingsStore`). That is
// the seam's design - one object, two views - so the doubles also prove the accessor works.
//
// `TestCatalog` is the model catalogue, with configurable credentials and availability.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use dpi_agent::AgentMessage;
use dpi_ai_core::{Extra, JsNumber, Model, ModelCost, ModelThinkingLevel, ProviderId};
// Two JSON types meet in this file and they are not interchangeable: the fixture is parsed as
// `serde_json::Value`, and the session seams take `dpi_ai_core::JsonValue` (an ordered map with its own
// round-tripping rules). `Value` is the fixture type, because that is most of the file; the seam
// parameters below are spelled `dpi_ai_core::JsonValue` in full.
use serde_json::Value;

use dpi_coding_agent::core::agent_session::seams::{
    CompactionSettings, ModelCatalog, ModelRoute, ModelRouteRequest, ResolvedAuth, RetrySettings,
    SessionEntry, SessionProjection, SessionStore, SettingsStore,
};
use dpi_coding_agent::core::agent_session_runtime::SessionImportFileNotFoundError;
use dpi_coding_agent::core::sdk::{
    CreateAgentSessionOptions, NoTools, PREFERRED_DEFAULTS, PendingEntry, ResolvedSessionOptions,
    SessionSettings, SessionTargets, apply_tool_modifiers, find_initial_model, get_tool_list_error,
    is_tool_modifier, preferred_default, resolve_session_options,
};
use dpi_coding_agent::session_cwd::SessionCwdSource;

/// The recorded fixture.
fn fixture() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/coding_agent_runtime_chain.json");
    let text = std::fs::read_to_string(&path)
        .expect("run tools/gen-golden.mjs coding_agent_runtime_chain to create the fixture");
    serde_json::from_str(&text).expect("the fixture is JSON")
}

/// Points the package directory at the original checkout, so a docs path in a message matches the fixture.
///
/// `get_package_dir` reads this environment variable first. The fixture records the path the TypeScript
/// resolved, which is `/home/malachi/pi/packages/coding-agent`, so setting it here makes the one message
/// that names a docs directory comparable.
fn pin_package_dir() {
    static PINNED: OnceLock<()> = OnceLock::new();
    PINNED.get_or_init(|| {
        // SAFETY: no other test in this binary reads this variable, and the write happens once.
        unsafe {
            std::env::set_var("DPI_PACKAGE_DIR", "/home/malachi/pi/packages/coding-agent");
        }
    });
}

/// A model level from the original's spelling.
fn level(name: &str) -> ModelThinkingLevel {
    match name {
        "off" => ModelThinkingLevel::Off,
        "minimal" => ModelThinkingLevel::Minimal,
        "low" => ModelThinkingLevel::Low,
        "medium" => ModelThinkingLevel::Medium,
        "high" => ModelThinkingLevel::High,
        "xhigh" => ModelThinkingLevel::Xhigh,
        "max" => ModelThinkingLevel::Max,
        other => panic!("unknown level {other}"),
    }
}

/// The original's spelling of a level.
fn level_name(level: ModelThinkingLevel) -> &'static str {
    match level {
        ModelThinkingLevel::Off => "off",
        ModelThinkingLevel::Minimal => "minimal",
        ModelThinkingLevel::Low => "low",
        ModelThinkingLevel::Medium => "medium",
        ModelThinkingLevel::High => "high",
        ModelThinkingLevel::Xhigh => "xhigh",
        ModelThinkingLevel::Max => "max",
    }
}

/// One of the fixture's `synth` models.
///
/// `thinking_level_map` stays absent, which is what the original's extension-provider path produces: a
/// registration's model reaches `Model` with a `thinkingLevelMap` only when the registration sets one, and
/// the fixture's registration does not. A reasoning model with no map offers every level up to `high`.
fn synth_model(entry: &Value, provider: &str) -> Model {
    let id = entry["id"].as_str().expect("an id");
    Model {
        model_type: None,
        id: id.to_owned(),
        name: entry["name"].as_str().unwrap_or(id).to_owned(),
        api: dpi_ai_core::Api::from("anthropic-messages"),
        provider: ProviderId::from(provider),
        base_url: "https://api.synth.invalid".to_owned(),
        input: Vec::new(),
        input_limits: None,
        cost: ModelCost::default(),
        headers: None,
        reasoning: entry["reasoning"].as_bool().unwrap_or(false),
        thinking_level_map: None,
        prompt_cache: None,
        context_window: JsNumber::new(entry["contextWindow"].as_f64().unwrap_or_default()),
        max_tokens: JsNumber::new(entry["maxTokens"].as_f64().unwrap_or_default()),
        sampling_params: None,
        sampling_params_by_thinking_level: None,
        compat: None,
        extra: Extra::new(),
    }
}

/// Every fixture model, in registration order.
fn synth_models(root: &Value) -> Vec<Model> {
    let provider = root["synth_provider"].as_str().expect("a provider");
    root["synth_models"]
        .as_array()
        .expect("the models")
        .iter()
        .map(|entry| synth_model(entry, provider))
        .collect()
}

/// The transcript store the module reads, and the session layer's view of the same object.
struct TestTargets {
    entries: Mutex<Vec<SessionEntry>>,
    next: AtomicUsize,
    cwd: String,
    /// This object as the session layer's trait object, so `store()` can hand out the same store without
    /// allocating on every call.
    shared: OnceLock<Arc<dyn SessionStore>>,
}

impl TestTargets {
    /// An empty store at `cwd`.
    fn new(cwd: &str) -> Arc<Self> {
        let targets = Arc::new(Self {
            entries: Mutex::new(Vec::new()),
            next: AtomicUsize::new(0),
            cwd: cwd.to_owned(),
            shared: OnceLock::new(),
        });
        let _ = targets
            .shared
            .set(Arc::clone(&targets) as Arc<dyn SessionStore>);
        targets
    }

    fn alloc(&self, prefix: &str) -> String {
        format!("{prefix}-{}", self.next.fetch_add(1, Ordering::SeqCst))
    }

    fn recorded(&self) -> Vec<SessionEntry> {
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

    /// Applies the resolved metadata entries in order, as `create_agent_session` does.
    fn apply(&self, resolved: &ResolvedSessionOptions) {
        for entry in &resolved.transcript_entries {
            match entry {
                PendingEntry::ModelChange { provider, model_id } => {
                    self.append_model_change(provider, model_id);
                }
                PendingEntry::ThinkingLevelChange { level } => {
                    self.append_thinking_level_change(*level);
                }
            }
        }
    }

    /// The branch as the fixture spells it: `kind:detail` per entry.
    fn branch_labels(&self) -> Vec<String> {
        self.recorded()
            .iter()
            .map(|entry| match entry {
                SessionEntry::ModelChange {
                    provider, model_id, ..
                } => format!("model_change:{provider}/{model_id}"),
                SessionEntry::ThinkingLevelChange { level, .. } => {
                    format!("thinking_level:{}", level_name(*level))
                }
                SessionEntry::Message { .. } => "message".to_owned(),
                other => other.kind().to_owned(),
            })
            .collect()
    }
}

impl SessionCwdSource for TestTargets {
    fn cwd(&self) -> &str {
        &self.cwd
    }

    fn session_file(&self) -> Option<&str> {
        None
    }
}

impl SessionTargets for TestTargets {
    fn store(&self) -> &Arc<dyn SessionStore> {
        self.shared.get().expect("constructed by `new`")
    }

    fn session_dir(&self) -> String {
        "/tmp/dpi-chain-sessions".to_owned()
    }

    fn is_persisted(&self) -> bool {
        false
    }
}

impl SessionStore for TestTargets {
    fn session_id(&self) -> String {
        "test-session".to_owned()
    }

    fn session_file(&self) -> Option<String> {
        None
    }

    fn session_name(&self) -> Option<String> {
        None
    }

    fn cwd(&self) -> String {
        self.cwd.clone()
    }

    fn branch(&self) -> Vec<SessionEntry> {
        self.recorded()
    }

    fn branch_entries(&self) -> Vec<dpi_coding_agent::session_manager::SessionEntry> {
        // This double keeps the session's entry view, not a file; no test compacts against it.
        Vec::new()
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
        let mut projection = SessionProjection::default();
        for entry in self.recorded() {
            if let SessionEntry::Message { id, message } = entry {
                projection.messages.push(message.clone());
                projection.entries.push(
                    dpi_coding_agent::core::agent_session::seams::ProjectedEntry {
                        source_entry_id: id,
                        messages: vec![message],
                    },
                );
            }
        }
        projection
    }

    fn append_message(&self, message: AgentMessage) -> String {
        let id = self.alloc("message");
        self.push(SessionEntry::Message { id, message })
    }

    fn append_custom_message(
        &self,
        _custom_type: &str,
        _content: dpi_coding_agent::messages::MessageContent,
        _display: bool,
        _details: Option<dpi_ai_core::JsonValue>,
    ) -> String {
        self.alloc("custom")
    }

    fn append_custom_entry(
        &self,
        _custom_type: &str,
        _data: Option<dpi_ai_core::JsonValue>,
    ) -> String {
        self.alloc("custom-entry")
    }

    fn append_context_edit(
        &self,
        _target_id: &str,
        _replacement: Option<dpi_ai_core::JsonValue>,
    ) -> String {
        self.alloc("edit")
    }

    fn append_compaction(
        &self,
        summary: &str,
        _first_kept_entry_id: &str,
        _tokens_before: f64,
        _details: Option<dpi_ai_core::JsonValue>,
        _from_extension: bool,
        _usage: Option<dpi_ai_core::Usage>,
    ) -> String {
        let id = self.alloc("compaction");
        self.push(SessionEntry::Compaction {
            tokens_before: 0,
            id,
            timestamp_ms: 0.0,
            summary: summary.to_owned(),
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

    fn append_session_info(&self, _name: &str) -> String {
        self.alloc("info")
    }

    fn append_label_change(&self, _entry_id: &str, _label: &str) -> String {
        self.alloc("label")
    }

    fn branch_with_summary(
        &self,
        _new_leaf: Option<&str>,
        _summary: &str,
        _details: Option<dpi_ai_core::JsonValue>,
        _from_extension: bool,
        _usage: Option<dpi_ai_core::Usage>,
    ) -> String {
        self.alloc("summary")
    }

    fn branch_to(&self, _entry_id: &str) {}

    fn reset_leaf(&self) {}

    fn fork_for_preview(&self) -> Option<Box<dyn SessionStore>> {
        None
    }
}

/// The settings the module reads, and the session layer's view of the same object.
struct TestSettings {
    settings: Arc<dyn SettingsStore>,
    default_provider: Option<String>,
    default_model: Option<String>,
    default_thinking_level: Option<ModelThinkingLevel>,
    model_thinking_levels: Vec<(String, ModelThinkingLevel)>,
    default_tools: Option<Vec<String>>,
    block_images: bool,
}

impl TestSettings {
    /// Settings with no saved default model and no `defaultTools`.
    fn new(settings: Arc<dyn SettingsStore>) -> Arc<Self> {
        Arc::new(Self {
            settings,
            default_provider: None,
            default_model: None,
            default_thinking_level: None,
            model_thinking_levels: Vec::new(),
            default_tools: None,
            block_images: false,
        })
    }
}

impl SessionSettings for TestSettings {
    fn settings(&self) -> &Arc<dyn SettingsStore> {
        &self.settings
    }

    fn default_provider(&self) -> Option<String> {
        self.default_provider.clone()
    }

    fn default_model(&self) -> Option<String> {
        self.default_model.clone()
    }

    fn default_thinking_level(&self) -> Option<ModelThinkingLevel> {
        self.default_thinking_level
    }

    fn model_thinking_level(&self, provider: &str, model_id: &str) -> Option<ModelThinkingLevel> {
        let key = format!("{provider}/{model_id}");
        self.model_thinking_levels
            .iter()
            .find(|(candidate, _)| *candidate == key)
            .map(|(_, level)| *level)
    }

    fn all_model_thinking_levels(&self) -> Vec<(String, ModelThinkingLevel)> {
        self.model_thinking_levels.clone()
    }

    fn default_tools(&self) -> Option<Vec<String>> {
        self.default_tools.clone()
    }

    fn block_images(&self) -> bool {
        self.block_images
    }
}

/// The model catalogue: the fixture's models, with configurable credentials and availability.
struct TestCatalog {
    models: Vec<Model>,
    /// Providers that have stored credentials.
    authenticated: Vec<String>,
    /// Whether every model is available. A model is available when its provider authenticated.
    all_available: bool,
}

impl TestCatalog {
    /// A catalogue over `models`, with `authenticated` providers.
    fn new(models: Vec<Model>, authenticated: Vec<String>) -> Self {
        Self {
            models,
            authenticated,
            all_available: true,
        }
    }
}

#[async_trait]
impl ModelCatalog for TestCatalog {
    fn get_model(&self, provider: &str, model_id: &str) -> Option<Model> {
        self.models
            .iter()
            .find(|model| model.provider.as_str() == provider && model.id == model_id)
            .cloned()
    }

    fn get_physical_model(&self, provider: &str, model_id: &str) -> Option<Model> {
        self.get_model(provider, model_id)
    }

    fn available_models(&self) -> Vec<Model> {
        if !self.all_available {
            return Vec::new();
        }
        self.models
            .iter()
            .filter(|model| {
                self.authenticated
                    .iter()
                    .any(|id| id == model.provider.as_str())
            })
            .cloned()
            .collect()
    }

    fn has_configured_auth(&self, provider: &str) -> bool {
        self.authenticated.iter().any(|id| id == provider)
    }

    fn is_using_oauth(&self, _provider: &str) -> bool {
        false
    }

    async fn auth(&self, _model: &Model) -> Result<ResolvedAuth, String> {
        Ok(ResolvedAuth {
            api_key: Some("synthetic-key".to_owned()),
            headers: None,
            base_url: None,
            env: None,
        })
    }

    async fn check_auth(&self, provider: &str) -> bool {
        self.has_configured_auth(provider)
    }

    async fn resolve_model(
        &self,
        request: ModelRouteRequest,
        _signal: &dpi_ai_core::CancelToken,
    ) -> Result<ModelRoute, String> {
        Ok(ModelRoute {
            model: request.model,
            thinking_level: request.thinking_level,
            state: None,
        })
    }

    fn is_virtual(&self, _model: &Model) -> bool {
        false
    }
}

/// The session layer's `SettingsStore`, answered from defaults: the chain reads its own `TestSettings`
/// members, and the session layer is only handed this object.
struct PlainSettings;

impl SettingsStore for PlainSettings {
    fn is_project_trusted(&self) -> bool {
        true
    }
    fn image_auto_resize(&self) -> bool {
        false
    }
    fn shell_command_prefix(&self) -> String {
        String::new()
    }
    fn shell_path(&self) -> Option<String> {
        None
    }
    fn compaction_settings(&self, _model: Option<&Model>) -> CompactionSettings {
        CompactionSettings {
            enabled: true,
            reserve_tokens: 1000.0,
            keep_recent_tokens: 100.0,
        }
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
        RetrySettings {
            enabled: false,
            max_retries: 0,
            base_delay_ms: 0.0,
            max_agent_delay_ms: 0.0,
        }
    }
    fn compaction_enabled(&self) -> bool {
        true
    }
    fn set_compaction_enabled(&self, _enabled: bool) -> bool {
        true
    }
    fn retry_enabled(&self) -> bool {
        false
    }
    fn set_retry_enabled(&self, _enabled: bool) -> bool {
        true
    }
    fn steering_mode(&self) -> dpi_agent::QueueMode {
        dpi_agent::QueueMode::OneAtATime
    }
    fn set_steering_mode(&self, _mode: dpi_agent::QueueMode) -> bool {
        true
    }
    fn follow_up_mode(&self) -> dpi_agent::QueueMode {
        dpi_agent::QueueMode::OneAtATime
    }
    fn set_follow_up_mode(&self, _mode: dpi_agent::QueueMode) -> bool {
        true
    }
    fn model_thinking_level(&self, _provider: &str, _model_id: &str) -> Option<ModelThinkingLevel> {
        None
    }
    fn default_thinking_level(&self) -> Option<ModelThinkingLevel> {
        None
    }
    fn set_default_thinking_level(&self, _level: ModelThinkingLevel) -> bool {
        true
    }
    fn set_default_model_and_provider(&self, _provider: &str, _model_id: &str) -> bool {
        true
    }
    fn enabled_models(&self) -> Option<Vec<String>> {
        None
    }
    fn set_enabled_models(&self, _patterns: Vec<String>) -> bool {
        true
    }
    fn default_tools(&self) -> Option<Vec<String>> {
        None
    }
    fn theme(&self) -> Option<String> {
        None
    }
    fn reload(&self) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `isToolModifier` over the fixture's corpus, then the two rules it feeds.
    ///
    /// Each row checks all three answers, because they are one decision: a list is modifiers, or it is
    /// names, and which it is decides both the refusal and the result.
    #[test]
    fn the_tool_lists_match_the_recorded_answers() {
        let fixture = fixture();
        for case in fixture["tool_lists"].as_array().expect("the corpus") {
            // The base the suite applied the modifiers to is recorded in the fixture, so this compares
            // the rule and not this crate's idea of the default tools.
            let defaults: Vec<String> = strings(&case["base"]);
            let entries: Vec<String> = case["entries"]
                .as_array()
                .expect("entries")
                .iter()
                .map(|entry| entry.as_str().expect("a string").to_owned())
                .collect();
            let is_modifier: Vec<bool> = case["is_modifier"]
                .as_array()
                .expect("the flags")
                .iter()
                .map(|flag| flag.as_bool().expect("a bool"))
                .collect();
            let error = case["error"].as_str().map(str::to_owned);
            let to_empty: Vec<String> = strings(&case["applied_to_empty"]);
            let to_defaults: Vec<String> = strings(&case["applied_to_defaults"]);

            assert_eq!(
                entries
                    .iter()
                    .map(|entry| is_tool_modifier(entry))
                    .collect::<Vec<_>>(),
                is_modifier,
                "isToolModifier over {entries:?}"
            );
            assert_eq!(
                get_tool_list_error(&entries),
                error,
                "getToolListError over {entries:?}"
            );
            assert_eq!(
                apply_tool_modifiers(&[], &entries),
                to_empty,
                "applyToolModifiers([], {entries:?})"
            );
            assert_eq!(
                apply_tool_modifiers(&defaults, &entries),
                to_defaults,
                "applyToolModifiers(defaults, {entries:?})"
            );
        }
    }

    /// The preferred-model table: its length, its ends, and that a lookup finds an entry.
    ///
    /// The order is behaviour rather than presentation - [`find_initial_model`]'s step 3 walks the table and
    /// takes the first available entry - so the two ends are pinned, and the length catches a dropped row.
    #[test]
    fn the_preferred_default_table_is_the_originals() {
        assert_eq!(PREFERRED_DEFAULTS.len(), 42);
        assert_eq!(
            PREFERRED_DEFAULTS[0],
            ("amazon-bedrock", "us.anthropic.claude-opus-5-5")
        );
        assert_eq!(
            PREFERRED_DEFAULTS[PREFERRED_DEFAULTS.len() - 1],
            ("xiaomi-token-plan-sgp", "mimo-v2.6-pro")
        );
        assert_eq!(preferred_default("anthropic"), Some("claude-opus-5-5"));
        assert_eq!(preferred_default("not-a-provider"), None);
    }

    /// `findInitialModel` over the fixture's five inputs.
    #[tokio::test]
    async fn find_initial_model_matches_the_recorded_answers() {
        let fixture = fixture();
        let models = synth_models(&fixture);
        let provider = fixture["synth_provider"]
            .as_str()
            .expect("a provider")
            .to_owned();
        let catalog = TestCatalog::new(models, vec![provider]);
        for case in fixture["find_initial_model"].as_array().expect("the cases") {
            let input = &case["input"];
            let scoped: Vec<dpi_coding_agent::core::sdk::ScopedModel> =
                if input["has_scoped_models"].as_bool().unwrap_or(false) {
                    vec![dpi_coding_agent::core::sdk::ScopedModel {
                        model: catalog
                            .get_model("synth", "alpha")
                            .expect("the fixture's first model"),
                        thinking_level: None,
                    }]
                } else {
                    Vec::new()
                };
            let levels: Vec<(String, ModelThinkingLevel)> = input["model_thinking_levels"]
                .as_object()
                .expect("the map")
                .iter()
                .map(|(key, value)| (key.clone(), level(value.as_str().expect("a level"))))
                .collect();
            let result = find_initial_model(
                &catalog,
                input["default_provider"].as_str(),
                input["default_model_id"].as_str(),
                input["default_thinking_level"].as_str().map(level),
                &levels,
                &scoped,
                input["isContinuing"].as_bool().unwrap_or(false),
            );
            let label = case["label"].as_str().expect("a label");
            assert_eq!(
                result.model.as_ref().map(|model| format!(
                    "{}/{}",
                    model.provider.as_str(),
                    model.id
                )),
                case["model"].as_str().map(str::to_owned),
                "findInitialModel model for {label}"
            );
            assert_eq!(
                level_name(result.thinking_level),
                case["thinking_level"].as_str().expect("a level"),
                "findInitialModel level for {label}"
            );
        }
    }

    /// `resolveSessionOptions` over the fixture's thirteen shapes, with the branch it would write.
    #[tokio::test]
    async fn the_resolved_session_options_match_the_recorded_answers() {
        pin_package_dir();
        let fixture = fixture();
        let models = synth_models(&fixture);
        let provider = fixture["synth_provider"]
            .as_str()
            .expect("a provider")
            .to_owned();
        for case in fixture["create_session"].as_array().expect("the cases") {
            let label = case["label"].as_str().expect("a label");
            let models = models.clone();
            let provider = provider.clone();
            let store = TestTargets::new("/tmp/dpi-chain-project");
            let settings = TestSettings::new(Arc::new(PlainSettings));
            let (options, existing) = options_for(label, &fixture, &models);
            for entry in existing {
                store.push(entry);
            }
            // A resume with no credentials, and the no-model case, authenticate nobody.
            let authenticated =
                if label.contains("no credentials") || label == "no models available" {
                    Vec::new()
                } else {
                    vec![provider]
                };
            let catalog = TestCatalog::new(models, authenticated);

            let resolved =
                resolve_session_options(&options, store.as_ref(), settings.as_ref(), &catalog)
                    .await;
            if let Some(expected) = case.get("error").and_then(Value::as_str) {
                assert_eq!(
                    resolved
                        .expect_err("the fixture records a refusal")
                        .to_string(),
                    expected,
                    "the refusal for {label}"
                );
                continue;
            }
            let resolved = resolved.expect("the fixture records a decision");
            store.apply(&resolved);

            // The original's `Agent` holds a placeholder model when there is none, and the fixture records
            // that placeholder. A resolved `None` is the same state: nothing was chosen.
            let expected_model = case["model"].as_str().expect("a model");
            let expected_model = if expected_model == "unknown/unknown" {
                None
            } else {
                Some(expected_model.to_owned())
            };
            assert_eq!(
                resolved.model.as_ref().map(|model| format!(
                    "{}/{}",
                    model.provider.as_str(),
                    model.id
                )),
                expected_model,
                "model for {label}"
            );
            assert_eq!(
                level_name(resolved.thinking_level),
                case["thinking_level"].as_str().expect("a level"),
                "thinking level for {label}"
            );
            assert_eq!(
                resolved.initial_active_tool_names,
                strings(&case["tools"]),
                "tool names for {label}"
            );
            assert_eq!(
                resolved.model_fallback_message,
                case["fallback"].as_str().map(str::to_owned),
                "fallback message for {label}"
            );
            assert_eq!(
                store.branch_labels(),
                strings(&case["branch"]),
                "the branch for {label}"
            );
        }
    }

    /// The options and the pre-existing transcript a fixture case describes.
    ///
    /// Keyed by label rather than driven from the fixture's JSON: the fixture records what the original
    /// *decided*, and the options that produce those decisions are the input the test states for itself, the
    /// way the TypeScript suite states them.
    fn options_for(
        label: &str,
        fixture: &Value,
        models: &[Model],
    ) -> (CreateAgentSessionOptions, Vec<SessionEntry>) {
        let provider = fixture["synth_provider"].as_str().expect("a provider");
        let by_id = |id: &str| {
            models
                .iter()
                .find(|model| model.id == id)
                .cloned()
                .expect("the fixture names a model it registered")
        };
        let base = CreateAgentSessionOptions {
            cwd: Some("/tmp/dpi-chain-project".to_owned()),
            agent_dir: Some("/tmp/dpi-chain-agent".to_owned()),
            ..CreateAgentSessionOptions::default()
        };
        let names = |entries: &[&str]| entries.iter().map(|name| (*name).to_owned()).collect();
        match label {
            "default" => (base, Vec::new()),
            "tools allowlist" => (
                CreateAgentSessionOptions {
                    tools: Some(names(&["read", "grep"])),
                    ..base
                },
                Vec::new(),
            ),
            "tools modifiers amend the defaults" => (
                CreateAgentSessionOptions {
                    tools: Some(names(&["+grep", "-bash"])),
                    ..base
                },
                Vec::new(),
            ),
            "noTools all" => (
                CreateAgentSessionOptions {
                    no_tools: Some(NoTools::All),
                    ..base
                },
                Vec::new(),
            ),
            "noTools builtin" => (
                CreateAgentSessionOptions {
                    no_tools: Some(NoTools::Builtin),
                    ..base
                },
                Vec::new(),
            ),
            "excludeTools after tools" => (
                CreateAgentSessionOptions {
                    tools: Some(names(&["read", "grep", "bash"])),
                    exclude_tools: Some(names(&["grep"])),
                    ..base
                },
                Vec::new(),
            ),
            "mixed tool list" => (
                CreateAgentSessionOptions {
                    tools: Some(names(&["read", "+grep"])),
                    ..base
                },
                Vec::new(),
            ),
            "explicit thinking level" => (
                CreateAgentSessionOptions {
                    thinking_level: Some(ModelThinkingLevel::High),
                    ..base
                },
                Vec::new(),
            ),
            "explicit model clamps the level" => (
                CreateAgentSessionOptions {
                    model: Some(by_id("beta")),
                    thinking_level: Some(ModelThinkingLevel::High),
                    ..base
                },
                Vec::new(),
            ),
            "resume with a recorded level" | "resume with no credentials" => {
                (base, transcript(provider, true))
            }
            "resume without a recorded level" => (base, transcript(provider, false)),
            "no models available" => (base, Vec::new()),
            other => panic!("the fixture has a case {other} this test does not describe"),
        }
    }

    /// The transcript the two resume cases start from: a model change, optionally a level, then a message.
    fn transcript(provider: &str, with_level: bool) -> Vec<SessionEntry> {
        let mut entries = vec![SessionEntry::ModelChange {
            id: "model-0".to_owned(),
            provider: provider.to_owned(),
            model_id: "beta".to_owned(),
        }];
        if with_level {
            entries.push(SessionEntry::ThinkingLevelChange {
                id: "level-0".to_owned(),
                level: ModelThinkingLevel::High,
            });
        }
        entries.push(SessionEntry::Message {
            id: "message-0".to_owned(),
            message: AgentMessage::user_text("hello", JsNumber::new(1.0)),
        });
        entries
    }

    /// A JSON array of strings.
    fn strings(value: &Value) -> Vec<String> {
        value
            .as_array()
            .unwrap_or_else(|| panic!("expected an array, found {value}"))
            .iter()
            .map(|entry| entry.as_str().expect("a string").to_owned())
            .collect()
    }

    /// The import refusal's text, which a caller shows verbatim.
    #[test]
    fn the_import_error_matches_the_recorded_message() {
        let fixture = fixture();
        let error = SessionImportFileNotFoundError {
            file_path: "/tmp/missing.jsonl".to_owned(),
        };
        assert_eq!(
            Some(error.message()),
            fixture["import_error"].as_str().map(str::to_owned)
        );
    }

    /// The services member list, which is the shape a caller destructures.
    #[test]
    fn the_services_members_are_the_recorded_ones() {
        let fixture = fixture();
        assert_eq!(
            strings(&fixture["services"]["members"]),
            vec![
                "agentDir",
                "cwd",
                "diagnostics",
                "modelRuntime",
                "resourceLoader",
                "settingsManager"
            ]
        );
    }
}
