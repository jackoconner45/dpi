// Live extension binding: a `.js` file in the user's agent directory must actually run when a real
// session is prompted, not just when the runner is driven by its oracle test.
//
// The observable side effect is a command registered from inside the `input` handler. The scripted
// engine reaches the same command table the runner exposes, so seeing the command after the prompt
// proves the handler ran in the live session rather than at load time.

mod agent_session_support;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_session_support::{
    CannedSummarizer, EmptyResources, MemoryModels, MemorySettings, MemoryStore, ScriptedCompactor,
    ScriptedProvider, TestPrompt, Turn, model,
};
use dpi_agent::{AgentInitialState, AgentOptions, StreamFn};
use dpi_coding_agent::core::agent_session::config::{PromptOptions, SessionDependencies};
use dpi_coding_agent::core::agent_session::seams::{
    BranchSummarizer, Compactor, ModelCatalog, ResourceProvider, SessionStore, SettingsStore,
};
use dpi_coding_agent::core::agent_session::{AgentSession, ExtensionRuntime};
use dpi_coding_agent::core::extensions::runtime_binding::ExtensionRuntimeBinding;
use dpi_coding_agent::extensions::ExtensionMode;
use dpi_coding_agent::extensions::SessionStartReason;

/// A throwaway agent directory with one level of extension discovery under it.
struct TempAgentDir {
    root: PathBuf,
}

impl TempAgentDir {
    fn new() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("the clock is after the epoch")
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("dpi-live-ext-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(root.join("extensions")).expect("create the extensions directory");
        Self { root }
    }

    fn agent_dir(&self) -> &Path {
        &self.root
    }

    fn write_extension(&self, file: &str, source: &str) {
        std::fs::write(self.root.join("extensions").join(file), source)
            .expect("write the extension");
    }
}

impl Drop for TempAgentDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn a_discovered_scripted_extension_handles_a_live_prompt() {
    let temp = TempAgentDir::new();
    // The command is registered from *inside* the handler, so finding it after the prompt is proof
    // that the extension saw the event in the running session.
    temp.write_extension(
        "probe.js",
        r#"
        module.exports = function (api) {
            api.on("input", function (event) {
                if (event.text === "hello live") {
                    api.registerCommand("saw_input", { description: "the input handler ran" });
                }
            });
        };
        "#,
    );

    let cwd = PathBuf::from("/tmp/dpi-live-ext-cwd");
    let runtime = Arc::new(ExtensionRuntimeBinding::discover(
        &cwd,
        temp.agent_dir(),
        ExtensionMode::Tui,
    ));
    assert!(
        runtime.load_errors().is_empty(),
        "the extension failed to load: {:?}",
        runtime.load_errors()
    );
    assert!(
        runtime.has_handlers("input"),
        "the scripted input handler was not discovered"
    );

    let provider = ScriptedProvider::new(vec![Turn::Text("done".to_owned())]);
    let store = MemoryStore::new();
    let settings = Arc::new(MemorySettings::default());
    let model = model(128_000.0, 16_384.0, false);
    let deps = SessionDependencies {
        store: Arc::clone(&store) as Arc<dyn SessionStore>,
        settings: Arc::clone(&settings) as Arc<dyn SettingsStore>,
        models: MemoryModels::new(model.clone()) as Arc<dyn ModelCatalog>,
        resources: EmptyResources::new() as Arc<dyn ResourceProvider>,
        compactor: ScriptedCompactor::new("summary") as Arc<dyn Compactor>,
        summarizer: Arc::new(CannedSummarizer) as Arc<dyn BranchSummarizer>,
        extensions: runtime.clone(),
        builtin_tools: Arc::new(Vec::new()),
        prompt_builder: Arc::new(TestPrompt),
        exporter: None,
        bug_reporter: None,
        theme_exists: Arc::new(|_| false),
        cache_warmer: None,
        cwd: cwd.to_string_lossy().into_owned(),
        clock: Arc::new(dpi_agent::FrozenClock::at(0.0)),
        scoped_models: Vec::new(),
        initial_active_tool_names: Some(Vec::new()),
        uses_default_tools: false,
        default_tool_modifiers: Vec::new(),
        allowed_tool_names: None,
        excluded_tool_names: None,
        extension_mode: ExtensionMode::Tui,
        session_start_reason: SessionStartReason::Startup,
        previous_session_file: None,
    };
    let session = AgentSession::create(
        deps,
        AgentOptions {
            stream_fn: Arc::clone(&provider) as Arc<dyn StreamFn>,
            initial_state: AgentInitialState {
                model: Some(model),
                ..AgentInitialState::default()
            },
            ..AgentOptions::default()
        },
    );
    session
        .prompt("hello live", PromptOptions::default())
        .await
        .expect("the prompt runs");

    let command = runtime
        .command("saw_input")
        .expect("the input handler registered a command during the live prompt");
    assert_eq!(command.description, "the input handler ran");
}
