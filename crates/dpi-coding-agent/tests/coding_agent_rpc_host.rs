// The RPC host against a live session: `run_with` drives the original's command loop, and the JSONL it
// writes is the protocol's.
//
// Every expectation here is derived from `modes/rpc/rpc-mode.ts`: one response envelope per command, a
// prompt's response before the events it started, `state` read from the session, and a failure envelope
// for an unknown command. The session itself is the real one - turn loop, tool pipeline, event
// reduction - with a scripted provider and a store the test can read, which is what
// `tests/agent_session_support.rs` exists for.
//
// The command stream is driven step by step rather than replayed up front: a prompt starts a run that
// continues after its response, so the test must be able to wait for the state it is about to assert.
// That is also what lets the abort case keep a turn genuinely in flight.

mod agent_session_support;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_session_support::{
    CannedSummarizer, EmptyResources, MemoryModels, MemorySettings, ScriptedCompactor,
    ScriptedExtensions, ScriptedProvider, TestPrompt, Turn, model,
};
use async_trait::async_trait;
use dpi_agent::{AgentInitialState, AgentMessage, AgentOptions, StreamFn};
use dpi_ai_core::{JsNumber, JsonValue, ModelThinkingLevel, Usage};
use dpi_coding_agent::core::agent_session::AgentSession;
use dpi_coding_agent::core::agent_session::config::SessionDependencies;
use dpi_coding_agent::core::agent_session::seams::{
    ContextFile, ModelCatalog, ProjectedEntry, PromptTemplate, ResourceProvider, SessionEntry,
    SessionProjection, SessionStore, SettingsStore, Skill,
};
use dpi_coding_agent::core::agent_session_runtime::futures_like::CreateRuntimeFuture;
use dpi_coding_agent::core::agent_session_runtime::{
    AgentSessionRuntime, CreateAgentSessionRuntimeResult, ForkPosition, RuntimeDependencies,
    RuntimeTarget, SessionFactory, SessionTeardown, StartReason,
};
use dpi_coding_agent::core::agent_session_services::{
    AgentSessionServices, ExtensionRuntimeQueues, LoadExtensionsResult, ResourceLoader,
};
use dpi_coding_agent::core::model_runtime::{ModelRuntime, ModelRuntimeOptions};
use dpi_coding_agent::core::provider_composer::ConfigComposer;
use dpi_coding_agent::core::sdk::{CreateAgentSessionResult, SessionTargets};
use dpi_coding_agent::messages::MessageContent;
use dpi_coding_agent::modes::print_mode::ModeOutput;
use dpi_coding_agent::modes::rpc::host::run_with;
use dpi_coding_agent::modes::rpc::rpc_mode::{
    ExtensionUi, RpcHost, RpcInput, RpcSession, run_rpc_mode,
};
use dpi_coding_agent::modes::rpc::rpc_types::{RpcCommandSource, RpcSessionState};
use dpi_coding_agent::session_cwd::SessionCwdSource;
use dpi_coding_agent::session_manager::store::SessionTranscript;
use dpi_coding_agent::session_manager::{
    FixedSessionClock, NewSessionOptions, SessionClock, SessionEntry as FileSessionEntry,
    SessionManager,
};
use dpi_coding_agent::utils::paths::host_path_platform;

/// The working directory the session and its bash command run in; `/tmp` exists on every host this
/// test runs on, and nothing is written there.
const CWD: &str = "/tmp";

/// One stored entry and the parent it was appended under.
struct Stored {
    entry: SessionEntry,
    parent: Option<String>,
}

/// An in-memory transcript that keeps the parent chain, so `get_entries`/`get_tree` have a real tree.
#[derive(Default)]
struct RpcStore {
    entries: Mutex<Vec<Stored>>,
    leaf: Mutex<Option<String>>,
    name: Mutex<Option<String>>,
    /// The file this store claims to write, for a test of a session the transcript reads back.
    file: Mutex<Option<String>>,
    next: AtomicUsize,
}

impl RpcStore {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// A store that claims `path` as its session file, which `get_entries` reads.
    fn at(path: &str) -> Arc<Self> {
        Arc::new(Self {
            file: Mutex::new(Some(path.to_owned())),
            ..Self::default()
        })
    }

    fn alloc(&self, prefix: &str) -> String {
        format!("{prefix}-{}", self.next.fetch_add(1, Ordering::SeqCst))
    }

    fn recorded(&self) -> Vec<Stored> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|stored| Stored {
                entry: stored.entry.clone(),
                parent: stored.parent.clone(),
            })
            .collect()
    }

    /// Appends an entry under the current leaf and moves the leaf to it.
    fn push(&self, entry: SessionEntry) -> String {
        let id = entry.id().to_owned();
        let parent = self
            .leaf
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Stored {
                entry,
                parent: parent.filter(|parent| *parent != id),
            });
        *self
            .leaf
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(id.clone());
        id
    }
}

impl SessionStore for RpcStore {
    fn session_id(&self) -> String {
        "rpc-test-session".to_owned()
    }

    fn session_file(&self) -> Option<String> {
        self.file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn session_name(&self) -> Option<String> {
        self.name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn cwd(&self) -> String {
        CWD.to_owned()
    }

    fn branch(&self) -> Vec<SessionEntry> {
        self.recorded()
            .into_iter()
            .map(|stored| stored.entry)
            .collect()
    }

    fn branch_entries(&self) -> Vec<dpi_coding_agent::session_manager::SessionEntry> {
        // This double keeps the session's entry view, not a file: a compaction against it would find
        // nothing, and the tests that need one drive a real `SessionManager`.
        Vec::new()
    }

    fn entries(&self) -> Vec<SessionEntry> {
        self.branch()
    }

    fn entry(&self, id: &str) -> Option<SessionEntry> {
        self.recorded()
            .into_iter()
            .find(|stored| stored.entry.id() == id)
            .map(|stored| stored.entry)
    }

    fn parent_of(&self, id: &str) -> Option<String> {
        self.recorded()
            .into_iter()
            .find(|stored| stored.entry.id() == id)
            .and_then(|stored| stored.parent)
    }

    fn leaf_id(&self) -> Option<String> {
        self.leaf
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn projection(&self) -> SessionProjection {
        let mut projection = SessionProjection::default();
        for stored in self.recorded() {
            if let SessionEntry::Message { id, message } = stored.entry {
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
        custom_type: &str,
        _content: dpi_coding_agent::messages::MessageContent,
        _display: bool,
        _details: Option<JsonValue>,
    ) -> String {
        let id = self.alloc("custom");
        self.push(SessionEntry::Other {
            id,
            kind: format!("custom_message:{custom_type}"),
        })
    }

    fn append_custom_entry(&self, custom_type: &str, _data: Option<JsonValue>) -> String {
        let id = self.alloc("custom-entry");
        self.push(SessionEntry::Other {
            id,
            kind: format!("custom:{custom_type}"),
        })
    }

    fn append_context_edit(&self, target_id: &str, replacement: Option<JsonValue>) -> String {
        let id = self.alloc("edit");
        self.push(SessionEntry::ContextEdit {
            id,
            target_id: target_id.to_owned(),
            replacement,
        })
    }

    fn append_compaction(
        &self,
        summary: &str,
        _first_kept_entry_id: &str,
        _tokens_before: f64,
        _details: Option<JsonValue>,
        _from_extension: bool,
        _usage: Option<Usage>,
    ) -> String {
        let id = self.alloc("compaction");
        self.push(SessionEntry::Compaction {
            id,
            timestamp_ms: 0.0,
            summary: summary.to_owned(),
            tokens_before: _tokens_before as i64,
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

    fn append_session_info(&self, name: &str) -> String {
        *self
            .name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(name.to_owned());
        let id = self.alloc("info");
        self.push(SessionEntry::Other {
            id,
            kind: "session_info".to_owned(),
        })
    }

    fn append_label_change(&self, entry_id: &str, _label: &str) -> String {
        let id = self.alloc("label");
        self.push(SessionEntry::Other {
            id,
            kind: format!("label:{entry_id}"),
        })
    }

    fn branch_with_summary(
        &self,
        _new_leaf: Option<&str>,
        summary: &str,
        _details: Option<JsonValue>,
        _from_extension: bool,
        _usage: Option<Usage>,
    ) -> String {
        let id = self.alloc("branch-summary");
        self.push(SessionEntry::BranchSummary {
            id,
            summary: summary.to_owned(),
            timestamp_ms: 0.0,
            usage: None,
        })
    }

    fn branch_to(&self, entry_id: &str) {
        *self
            .leaf
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(entry_id.to_owned());
    }

    fn reset_leaf(&self) {
        *self
            .leaf
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    fn fork_for_preview(&self) -> Option<Box<dyn SessionStore>> {
        None
    }
}

/// The session manager view of [`RpcStore`].
struct RpcTargets {
    store: Arc<dyn SessionStore>,
    cwd: String,
    session_dir: String,
    persisted: bool,
}

impl SessionCwdSource for RpcTargets {
    fn cwd(&self) -> &str {
        &self.cwd
    }

    fn session_file(&self) -> Option<&str> {
        None
    }
}

impl SessionTargets for RpcTargets {
    fn store(&self) -> &Arc<dyn SessionStore> {
        &self.store
    }

    fn session_dir(&self) -> String {
        self.session_dir.clone()
    }

    fn is_persisted(&self) -> bool {
        self.persisted
    }
}

/// A resource loader with nothing configured.
struct EmptyLoader {
    queues: Arc<ExtensionRuntimeQueues>,
}

impl EmptyLoader {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            queues: Arc::new(ExtensionRuntimeQueues::default()),
        })
    }
}

impl ResourceLoader for EmptyLoader {
    fn extensions(&self) -> LoadExtensionsResult {
        LoadExtensionsResult::default()
    }

    fn runtime_queues(&self) -> &Arc<ExtensionRuntimeQueues> {
        &self.queues
    }

    fn reload(&self) -> Result<(), String> {
        Ok(())
    }
}

/// `SessionManager.open`/`create`/`inMemory` for the replacements a test may invoke.
struct TestSessions;

const SESSION_DIR: &str = "/tmp/dpi-rpc-host-sessions";

impl SessionFactory for TestSessions {
    fn open(
        &self,
        _path: &str,
        _session_dir: Option<&str>,
        _cwd_override: Option<&str>,
    ) -> Result<Arc<dyn SessionTargets>, String> {
        Err("switch_session is not available in this test".to_owned())
    }

    fn create(
        &self,
        _cwd: &str,
        _session_dir: &str,
        _parent_session: Option<&str>,
    ) -> Result<Arc<dyn SessionTargets>, String> {
        Ok(Arc::new(RpcTargets {
            store: RpcStore::new() as Arc<dyn SessionStore>,
            cwd: CWD.to_owned(),
            session_dir: SESSION_DIR.to_owned(),
            persisted: false,
        }))
    }

    fn in_memory(&self, _cwd: &str, _parent_session: Option<&str>) -> Arc<dyn SessionTargets> {
        Arc::new(RpcTargets {
            store: RpcStore::new() as Arc<dyn SessionStore>,
            cwd: CWD.to_owned(),
            session_dir: SESSION_DIR.to_owned(),
            persisted: false,
        })
    }
}

/// The extension runner as the replacements see it: nothing to cancel and nothing to shut down.
struct NoTeardown;

impl SessionTeardown for NoTeardown {
    fn before_switch(&self, _reason: StartReason, _target_session_file: Option<&str>) -> bool {
        false
    }

    fn before_fork(&self, _entry_id: &str, _position: ForkPosition) -> bool {
        false
    }

    fn shutdown(&self, _reason: StartReason, _target_session_file: Option<&str>) {}
}

/// The parts a new session is built from, kept so a replacement can build one too.
struct Parts {
    provider: Arc<ScriptedProvider>,
    model: dpi_ai_core::Model,
    settings_store: Arc<dyn SettingsStore>,
    catalog: Arc<dyn ModelCatalog>,
    resources: Arc<dyn ResourceProvider>,
    loader: Arc<dyn ResourceLoader>,
    model_runtime: Arc<ModelRuntime>,
    store: Arc<dyn SessionStore>,
}

impl Parts {
    fn new(provider: Arc<ScriptedProvider>) -> Arc<Self> {
        Self::with_resources(provider, EmptyResources::new() as Arc<dyn ResourceProvider>)
    }

    fn with_resources(
        provider: Arc<ScriptedProvider>,
        resources: Arc<dyn ResourceProvider>,
    ) -> Arc<Self> {
        let settings = Arc::new(MemorySettings::default());
        let model_runtime = Arc::new(ModelRuntime::build(
            ModelRuntimeOptions {
                // `Some(None)` is the original's explicit `null`: no `models.json` at all, so a test
                // never reads the machine's configuration.
                models_path: Some(None),
                ..ModelRuntimeOptions::default()
            },
            "/tmp/dpi-rpc-host-agent",
            Vec::new(),
            Arc::new(ConfigComposer::new()),
        ));
        Arc::new(Self {
            provider,
            model: model(128_000.0, 16_384.0, false),
            settings_store: Arc::clone(&settings) as Arc<dyn SettingsStore>,
            catalog: MemoryModels::new(model(128_000.0, 16_384.0, false)) as Arc<dyn ModelCatalog>,
            resources,
            loader: EmptyLoader::new() as Arc<dyn ResourceLoader>,
            model_runtime,
            store: RpcStore::new() as Arc<dyn SessionStore>,
        })
    }

    fn session(&self, store: Arc<dyn SessionStore>, cwd: &str) -> AgentSession {
        let deps = SessionDependencies {
            store,
            settings: Arc::clone(&self.settings_store),
            models: Arc::clone(&self.catalog),
            resources: Arc::clone(&self.resources),
            compactor: ScriptedCompactor::new("summary")
                as Arc<dyn dpi_coding_agent::core::agent_session::seams::Compactor>,
            summarizer: Arc::new(CannedSummarizer)
                as Arc<dyn dpi_coding_agent::core::agent_session::seams::BranchSummarizer>,
            extensions: ScriptedExtensions::none()
                as Arc<dyn dpi_coding_agent::core::agent_session::extensions::ExtensionRuntime>,
            builtin_tools: Arc::new(Vec::new()),
            prompt_builder: Arc::new(TestPrompt),
            exporter: None,
            bug_reporter: None,
            theme_exists: Arc::new(|_| false),
            cache_warmer: None,
            cwd: cwd.to_owned(),
            clock: Arc::new(dpi_agent::FrozenClock::at(0.0)),
            scoped_models: Vec::new(),
            initial_active_tool_names: Some(Vec::new()),
            uses_default_tools: false,
            default_tool_modifiers: Vec::new(),
            allowed_tool_names: None,
            excluded_tool_names: None,
            extension_mode: dpi_coding_agent::extensions::ExtensionMode::Print,
            session_start_reason: dpi_coding_agent::extensions::SessionStartReason::Startup,
            previous_session_file: None,
        };
        let agent_options = AgentOptions {
            stream_fn: Arc::clone(&self.provider) as Arc<dyn StreamFn>,
            initial_state: AgentInitialState {
                model: Some(self.model.clone()),
                ..AgentInitialState::default()
            },
            ..AgentOptions::default()
        };
        AgentSession::create(deps, agent_options)
    }

    fn services(&self, cwd: &str) -> AgentSessionServices {
        AgentSessionServices {
            cwd: cwd.to_owned(),
            agent_dir: "/tmp/dpi-rpc-host-agent".to_owned(),
            model_runtime: Arc::clone(&self.model_runtime),
            settings_manager: Arc::clone(&self.settings_store),
            resource_loader: Arc::clone(&self.loader),
            diagnostics: Vec::new(),
        }
    }
}

/// The output a test records: stdout chunks reassembled into lines, and stderr lines aside.
#[derive(Default)]
struct RecordingOutput {
    stdout: Mutex<String>,
    stderr: Mutex<Vec<String>>,
}

impl RecordingOutput {
    fn lines(&self) -> Vec<String> {
        self.stdout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn recorded_errors(&self) -> Vec<String> {
        self.stderr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Waits for the first stdout line whose JSON satisfies `predicate`.
    async fn wait_for(&self, what: &str, predicate: impl Fn(&JsonValue) -> bool) -> JsonValue {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            for line in self.lines() {
                if let Ok(value) = JsonValue::parse(&line)
                    && predicate(&value)
                {
                    return value;
                }
            }
            if tokio::time::Instant::now() > deadline {
                panic!(
                    "timed out waiting for {what}; stdout:\n{}\nstderr:\n{}",
                    self.lines().join("\n"),
                    self.recorded_errors().join("\n")
                );
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// The index of a line, matching on its raw text, for ordering assertions.
    fn position_of(&self, what: &str, predicate: impl Fn(&JsonValue) -> bool) -> usize {
        self.lines()
            .iter()
            .position(|line| {
                JsonValue::parse(line)
                    .map(|value| predicate(&value))
                    .unwrap_or(false)
            })
            .unwrap_or_else(|| panic!("no line for {what}"))
    }

    /// Whether a recorded line matches, without waiting for one.
    fn has(&self, predicate: impl Fn(&JsonValue) -> bool) -> bool {
        self.lines()
            .iter()
            .any(|line| JsonValue::parse(line).is_ok_and(|value| predicate(&value)))
    }
}

impl ModeOutput for RecordingOutput {
    fn write(&self, chunk: &str) {
        self.stdout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_str(chunk);
    }

    fn error(&self, line: &str) {
        self.stderr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(line.to_owned());
    }
}

/// A line source a test drives, which blocks after its script runs dry instead of reaching EOF.
#[derive(Default)]
struct ScriptedInput {
    lines: Mutex<VecDeque<String>>,
    closed: AtomicBool,
    notify: tokio::sync::Notify,
}

impl ScriptedInput {
    fn push(&self, line: &str) {
        self.lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(line.to_owned());
        self.notify.notify_one();
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        // Both: `notify_waiters` wakes a reader already waiting, and `notify_one` leaves a permit for
        // one that is between its closed check and its await.
        self.notify.notify_waiters();
        self.notify.notify_one();
    }
}

#[async_trait]
impl RpcInput for ScriptedInput {
    async fn next_line(&self) -> Option<String> {
        loop {
            let notified = self.notify.notified();
            {
                let mut lines = self
                    .lines
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(line) = lines.pop_front() {
                    return Some(line);
                }
            }
            if self.closed.load(Ordering::SeqCst) {
                return None;
            }
            notified.await;
        }
    }
}

/// A running RPC mode: the runtime task, its input and its recorded output.
struct Harness {
    provider: Arc<ScriptedProvider>,
    input: Arc<ScriptedInput>,
    output: Arc<RecordingOutput>,
    task: tokio::task::JoinHandle<i32>,
}

impl Harness {
    fn start(turns: Vec<Turn>) -> Self {
        Self::build(turns, None, None)
    }

    /// A harness whose session reads `store` instead of a fresh in-memory one, for a test that needs a
    /// store backed by a session file.
    fn start_over(turns: Vec<Turn>, store: Arc<dyn SessionStore>) -> Self {
        Self::build(turns, Some(store), None)
    }

    /// A harness whose session reads `resources` instead of having none configured.
    fn start_with_resources(turns: Vec<Turn>, resources: Arc<dyn ResourceProvider>) -> Self {
        Self::build(turns, None, Some(resources))
    }

    fn build(
        turns: Vec<Turn>,
        store: Option<Arc<dyn SessionStore>>,
        resources: Option<Arc<dyn ResourceProvider>>,
    ) -> Self {
        let mut parts = Parts::new(ScriptedProvider::new(turns));
        if let Some(resources) = resources {
            parts = Parts::with_resources(Arc::clone(&parts.provider), resources);
        }
        let store = store.unwrap_or_else(|| Arc::clone(&parts.store));
        let session = parts.session(Arc::clone(&store), CWD);
        let targets: Arc<dyn SessionTargets> = Arc::new(RpcTargets {
            persisted: store.session_file().is_some(),
            store: Arc::clone(&store),
            cwd: CWD.to_owned(),
            session_dir: SESSION_DIR.to_owned(),
        });
        let factory_parts = Arc::clone(&parts);
        let dependencies = Arc::new(RuntimeDependencies {
            sessions: Arc::new(TestSessions),
            teardown: Arc::new(NoTeardown),
            create_runtime: Arc::new(move |target: RuntimeTarget| -> CreateRuntimeFuture {
                let parts = Arc::clone(&factory_parts);
                Box::pin(async move {
                    let session =
                        parts.session(Arc::clone(target.session_manager.store()), &target.cwd);
                    Ok(CreateAgentSessionRuntimeResult {
                        result: CreateAgentSessionResult {
                            session,
                            extensions: LoadExtensionsResult::default(),
                            model_fallback_message: None,
                        },
                        services: parts.services(&target.cwd),
                        diagnostics: Vec::new(),
                    })
                })
            }),
        });
        let runtime = Arc::new(AgentSessionRuntime::new(
            session,
            targets,
            parts.services(CWD),
            dependencies,
            Vec::new(),
            None,
        ));
        let input = Arc::new(ScriptedInput::default());
        let output = Arc::new(RecordingOutput::default());
        let task_input: Arc<dyn RpcInput> = Arc::clone(&input) as Arc<dyn RpcInput>;
        let task_output: Arc<dyn ModeOutput> = Arc::clone(&output) as Arc<dyn ModeOutput>;
        let task = tokio::spawn(run_with(runtime, task_input, task_output));
        Self {
            provider: Arc::clone(&parts.provider),
            input,
            output,
            task,
        }
    }

    fn send(&self, line: &str) {
        self.input.push(line);
    }

    async fn response(&self, id: &str) -> JsonValue {
        self.output
            .wait_for(&format!("response {id}"), |value| {
                value.get("type").and_then(JsonValue::as_str) == Some("response")
                    && value.get("id").and_then(JsonValue::as_str) == Some(id)
            })
            .await
    }

    async fn event(&self, kind: &str) -> JsonValue {
        self.output
            .wait_for(&format!("event {kind}"), |value| {
                value.get("type").and_then(JsonValue::as_str) == Some(kind)
            })
            .await
    }

    /// Ends the input, waits for disposal, and answers the process exit code.
    async fn finish(self) -> i32 {
        self.input.close();
        self.task.await.expect("the RPC task ran")
    }
}

/// A data member of a response, as a string.
fn data_str<'a>(response: &'a JsonValue, key: &str) -> Option<&'a str> {
    response.get("data")?.get(key)?.as_str()
}

/// The `data` object of a response.
fn data(response: &JsonValue) -> &JsonValue {
    response.get("data").expect("a response with data")
}

/// A numeric `data` member of a response.
fn number_of(response: &JsonValue, key: &str) -> Option<f64> {
    data(response)
        .get(key)?
        .as_number()
        .map(|number| number.get())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prompt_answers_before_it_streams_and_the_session_reports_itself() {
    let harness = Harness::start(vec![Turn::Text("hi".to_owned())]);

    harness.send(r#"{"id":"1","type":"get_state"}"#);
    let state = harness.response("1").await;
    assert_eq!(data_str(&state, "sessionId"), Some("rpc-test-session"));
    assert_eq!(
        data(&state)
            .get("model")
            .and_then(|model| model.get("id"))
            .and_then(JsonValue::as_str),
        Some("test-model"),
        "the selected model is the whole model object"
    );
    assert_eq!(data_str(&state, "thinkingLevel"), Some("off"));
    assert_eq!(data_str(&state, "steeringMode"), Some("one-at-a-time"));
    assert_eq!(data_str(&state, "followUpMode"), Some("one-at-a-time"));
    assert_eq!(
        data(&state).get("isStreaming"),
        Some(&JsonValue::Bool(false))
    );
    assert_eq!(
        data(&state).get("autoCompactionEnabled"),
        Some(&JsonValue::Bool(false))
    );
    assert_eq!(number_of(&state, "messageCount"), Some(0.0));

    harness.send(r#"{"id":"2","type":"prompt","message":"hello"}"#);
    let accepted = harness.response("2").await;
    assert_eq!(data_str(&accepted, "disposition"), Some("started"));
    harness.event("agent_settled").await;

    // The original writes the response from `prompt`'s preflight, before the run's first event.
    let response_at = harness.output.position_of("the prompt response", |value| {
        value.get("id").and_then(JsonValue::as_str) == Some("2")
    });
    let first_event_at = harness.output.position_of("the first event", |value| {
        value.get("type").and_then(JsonValue::as_str) == Some("agent_start")
    });
    assert!(
        response_at < first_event_at,
        "the prompt response precedes the events it started"
    );
    assert_eq!(
        harness.provider.requests().len(),
        1,
        "one request reached the provider"
    );

    harness.send(r#"{"id":"3","type":"get_state"}"#);
    let after = harness.response("3").await;
    assert_eq!(
        number_of(&after, "messageCount"),
        Some(3.0),
        "the prompt patch, the user message and the response are on the transcript"
    );
    assert_eq!(
        data(&after).get("isStreaming"),
        Some(&JsonValue::Bool(false))
    );

    harness.send(r#"{"id":"4","type":"get_last_assistant_text"}"#);
    assert_eq!(data_str(&harness.response("4").await, "text"), Some("hi"));

    harness.send(r#"{"id":"5","type":"get_entries"}"#);
    let entries = harness.response("5").await;
    let entries = data(&entries)
        .get("entries")
        .and_then(JsonValue::as_array)
        .expect("an entries array");
    // The system entry is the prompt and tool state the run recorded, which the port writes as a
    // transcript message; then the user's message and the response.
    assert_eq!(entries.len(), 3);
    let roles: Vec<&str> = entries
        .iter()
        .filter_map(|entry| {
            entry
                .get("message")
                .and_then(|message| message.get("role"))
                .and_then(JsonValue::as_str)
        })
        .collect();
    assert_eq!(roles, vec!["system", "user", "assistant"]);
    for entry in entries {
        assert_eq!(
            entry.get("type").and_then(JsonValue::as_str),
            Some("message")
        );
    }
    assert_eq!(
        entries[0].get("parentId"),
        Some(&JsonValue::Null),
        "the first entry is a root"
    );
    for index in 1..entries.len() {
        assert_eq!(
            entries[index].get("parentId").and_then(JsonValue::as_str),
            entries[index - 1].get("id").and_then(JsonValue::as_str),
            "entry {index} follows the one before it"
        );
    }

    harness.send(r#"{"id":"6","type":"get_tree"}"#);
    let tree = harness.response("6").await;
    let tree = data(&tree)
        .get("tree")
        .and_then(JsonValue::as_array)
        .expect("a tree array");
    assert_eq!(tree.len(), 1, "one root");
    let children = tree[0]
        .get("children")
        .and_then(JsonValue::as_array)
        .expect("children");
    assert_eq!(children.len(), 1, "the root has one child");
    let grandchild = children[0]
        .get("children")
        .and_then(JsonValue::as_array)
        .expect("grandchildren");
    assert_eq!(grandchild.len(), 1);
    assert_eq!(
        grandchild[0]
            .get("entry")
            .and_then(|entry| entry.get("id"))
            .and_then(JsonValue::as_str),
        entries[2].get("id").and_then(JsonValue::as_str),
        "the tree reaches the response through the user message"
    );

    harness.send(r#"{"id":"7","type":"bash","command":"printf hi"}"#);
    let bash = harness.response("7").await;
    assert_eq!(data_str(&bash, "output"), Some("hi"));
    assert_eq!(number_of(&bash, "exitCode"), Some(0.0));
    assert_eq!(data(&bash).get("cancelled"), Some(&JsonValue::Bool(false)));

    harness.send(r#"{"id":"8","type":"set_session_name","name":"named"}"#);
    harness.response("8").await;
    harness.send(r#"{"id":"9","type":"get_state"}"#);
    assert_eq!(
        data_str(&harness.response("9").await, "sessionName"),
        Some("named")
    );

    let output = Arc::clone(&harness.output);
    assert_eq!(harness.finish().await, 0, "stdin EOF exits successfully");
    assert!(
        output.recorded_errors().is_empty(),
        "nothing was reported on stderr: {:?}",
        output.recorded_errors()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abort_is_read_while_a_turn_is_in_flight() {
    let harness = Harness::start(vec![Turn::Text("late".to_owned())]);
    let gate = harness.provider.hold();

    harness.send(r#"{"id":"1","type":"prompt","message":"hello"}"#);
    let accepted = harness.response("1").await;
    assert_eq!(data_str(&accepted, "disposition"), Some("started"));

    // The turn is blocked inside the provider, so the session reports itself streaming and the command
    // loop is still reading: that is what a prompt that awaited the run could not offer.
    harness.send(r#"{"id":"2","type":"get_state"}"#);
    let streaming = harness.response("2").await;
    assert_eq!(
        data(&streaming).get("isStreaming"),
        Some(&JsonValue::Bool(true))
    );

    harness.send(r#"{"id":"3","type":"abort"}"#);
    gate.add_permits(1);
    let aborted = harness.response("3").await;
    assert_eq!(
        aborted.get("success"),
        Some(&JsonValue::Bool(true)),
        "the abort is answered"
    );
    let settled = harness.event("agent_settled").await;
    assert_eq!(
        settled.get("aborted"),
        Some(&JsonValue::Bool(true)),
        "the settled event reports the abort"
    );

    assert_eq!(harness.finish().await, 0);
}

/// A prompt that arrives mid-run must name a streaming behavior; the refusal is the original's text,
/// and naming one queues instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prompt_while_streaming_needs_a_behavior() {
    let harness = Harness::start(vec![Turn::Text("late".to_owned())]);
    let gate = harness.provider.hold();
    harness.send(r#"{"id":"1","type":"prompt","message":"first"}"#);
    harness.response("1").await;

    harness.send(r#"{"id":"2","type":"prompt","message":"second"}"#);
    let refused = harness.response("2").await;
    assert_eq!(refused.get("success"), Some(&JsonValue::Bool(false)));
    assert_eq!(
        refused.get("error").and_then(JsonValue::as_str),
        Some(
            "Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message."
        )
    );

    harness.send(r#"{"id":"3","type":"steer","message":"aside"}"#);
    assert_eq!(
        data_str(&harness.response("3").await, "disposition"),
        Some("queued"),
        "a steer is queued behind the running turn"
    );

    harness.send(r#"{"id":"4","type":"clear_queue"}"#);
    let cleared = harness.response("4").await;
    assert_eq!(
        data(&cleared)
            .get("steering")
            .and_then(JsonValue::as_array)
            .map(<[JsonValue]>::len),
        Some(1),
        "the queued steer is reported by clear_queue"
    );

    harness.send(r#"{"id":"5","type":"abort"}"#);
    gate.add_permits(1);
    harness.response("5").await;
    assert_eq!(harness.finish().await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_command_answers_a_failure_envelope() {
    let harness = Harness::start(Vec::new());
    harness.send(r#"{"id":"x","type":"unknown_command"}"#);
    let failure = harness.response("x").await;
    assert_eq!(failure.get("success"), Some(&JsonValue::Bool(false)));
    assert_eq!(
        failure.get("command").and_then(JsonValue::as_str),
        Some("unknown_command")
    );
    assert_eq!(
        failure.get("error").and_then(JsonValue::as_str),
        Some("Unknown command: unknown_command")
    );
    assert_eq!(harness.finish().await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_session_replaces_the_one_being_driven() {
    let harness = Harness::start(Vec::new());
    harness.send(r#"{"id":"1","type":"new_session"}"#);
    let replaced = harness.response("1").await;
    assert_eq!(
        data(&replaced).get("cancelled"),
        Some(&JsonValue::Bool(false))
    );
    harness.send(r#"{"id":"2","type":"get_state"}"#);
    let state = harness.response("2").await;
    assert_eq!(
        number_of(&state, "messageCount"),
        Some(0.0),
        "the replacement starts empty"
    );
    assert_eq!(harness.finish().await, 0);
}

/// A switch to a session file this test cannot open answers a failure envelope and leaves the
/// session alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_switch_answers_a_failure_envelope() {
    let harness = Harness::start(Vec::new());
    harness.send(r#"{"id":"1","type":"switch_session","sessionPath":"/tmp/missing.jsonl"}"#);
    let refused = harness.response("1").await;
    assert_eq!(refused.get("success"), Some(&JsonValue::Bool(false)));
    assert_eq!(
        refused.get("command").and_then(JsonValue::as_str),
        Some("switch_session")
    );
    assert_eq!(
        refused.get("error").and_then(JsonValue::as_str),
        Some("switch_session is not available in this test")
    );
    assert_eq!(
        refused.get("data"),
        None,
        "a failure carries no data member"
    );
    harness.send(r#"{"id":"2","type":"get_state"}"#);
    assert_eq!(
        data_str(&harness.response("2").await, "sessionId"),
        Some("rpc-test-session"),
        "the session was not replaced"
    );
    assert_eq!(harness.finish().await, 0);
}

/// `bash` is answered with the id it was sent with on every update, and `abort_bash` is handled while
/// the command is still running: the abort's response is written before the command's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abort_bash_is_answered_while_the_command_runs() {
    let harness = Harness::start(Vec::new());
    // No newline: `printf` writes it straight into the pipe, the shell then sleeps well past the test.
    harness.send(r#"{"id":"b1","type":"bash","command":"printf started; sleep 5"}"#);

    // The first chunk proves the command is running, and that its update carries the command's id.
    let update = harness.event("bash_execution_update").await;
    assert_eq!(
        update.get("id").and_then(JsonValue::as_str),
        Some("b1"),
        "a bash update echoes the command id"
    );
    assert_eq!(
        update.get("delta").and_then(JsonValue::as_str),
        Some("started")
    );

    harness.send(r#"{"id":"b2","type":"abort_bash"}"#);
    let aborted = harness.response("b2").await;
    assert_eq!(aborted.get("success"), Some(&JsonValue::Bool(true)));
    assert!(
        !harness.output.has(|value| {
            value.get("type").and_then(JsonValue::as_str) == Some("response")
                && value.get("id").and_then(JsonValue::as_str) == Some("b1")
        }),
        "the shell command is still running when abort_bash is answered"
    );

    let bash = harness.response("b1").await;
    assert_eq!(
        bash.get("success"),
        Some(&JsonValue::Bool(true)),
        "a cancelled command is a result, not a failure"
    );
    assert_eq!(
        data(&bash).get("cancelled"),
        Some(&JsonValue::Bool(true)),
        "the command reports the abort"
    );
    assert_eq!(
        data(&bash).get("exitCode"),
        None,
        "a cancelled command has no exit code"
    );
    // The serial command loop this replaced could only answer the abort after `sleep` ended, so the
    // two positions are the assertion that the lines are handled concurrently.
    let abort_at = harness
        .output
        .position_of("the abort_bash response", |value| {
            value.get("id").and_then(JsonValue::as_str) == Some("b2")
        });
    let bash_at = harness.output.position_of("the bash response", |value| {
        value.get("type").and_then(JsonValue::as_str) == Some("response")
            && value.get("id").and_then(JsonValue::as_str) == Some("b1")
    });
    assert!(
        abort_at < bash_at,
        "the abort is answered before the command it cancelled"
    );

    assert_eq!(harness.finish().await, 0);
}

/// The `bash` command's `excludeFromContext` reaches the transcript entry, so a `!!` command is kept
/// out of the model's context the way the original's `recordBashResult` keeps it out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_excluded_bash_result_is_recorded_as_excluded() {
    let harness = Harness::start(Vec::new());
    harness.send(r#"{"id":"1","type":"bash","command":"printf hi","excludeFromContext":true}"#);
    let ran = harness.response("1").await;
    assert_eq!(ran.get("success"), Some(&JsonValue::Bool(true)));
    assert_eq!(data_str(&ran, "output"), Some("hi"));

    harness.send(r#"{"id":"2","type":"get_entries"}"#);
    let listing = harness.response("2").await;
    let entries = data(&listing)
        .get("entries")
        .and_then(JsonValue::as_array)
        .expect("an entries array");
    let entry = entries
        .iter()
        .find(|entry| {
            entry
                .get("message")
                .and_then(|message| message.get("role"))
                .and_then(JsonValue::as_str)
                == Some("bashExecution")
        })
        .expect("the command's transcript entry");
    assert_eq!(
        entry
            .get("message")
            .and_then(|message| message.get("excludeFromContext")),
        Some(&JsonValue::Bool(true)),
        "the flag is recorded, and the original writes it only when it is set"
    );
    assert_eq!(harness.finish().await, 0);
}

/// `fork` starts *before* its entry, so it must name a user message and answers its text; `clone`
/// starts *at* the leaf, so it accepts the assistant message the old leaf guess refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_starts_before_its_entry_and_clone_starts_at_the_leaf() {
    let harness = Harness::start(vec![Turn::Text("hi".to_owned())]);
    harness.send(r#"{"id":"1","type":"prompt","message":"hello"}"#);
    harness.response("1").await;
    harness.event("agent_settled").await;

    harness.send(r#"{"id":"2","type":"get_entries"}"#);
    let listing = harness.response("2").await;
    let entries = data(&listing)
        .get("entries")
        .and_then(JsonValue::as_array)
        .expect("an entries array");
    assert_eq!(entries.len(), 3);
    let ids: Vec<&str> = entries
        .iter()
        .map(|entry| entry.get("id").and_then(JsonValue::as_str).expect("an id"))
        .collect();
    let leaf = ids[2];
    let user_entry = ids[1];

    // The leaf is the assistant's response: `fork` starts before its entry, which must be a user
    // message, so this is refused. A port that guessed `at` from "the entry is the leaf" accepted it.
    harness.send(&format!(r#"{{"id":"3","type":"fork","entryId":"{leaf}"}}"#));
    let refused = harness.response("3").await;
    assert_eq!(refused.get("success"), Some(&JsonValue::Bool(false)));
    assert_eq!(
        refused.get("error").and_then(JsonValue::as_str),
        Some("Invalid entry ID for forking")
    );

    harness.send(&format!(
        r#"{{"id":"4","type":"fork","entryId":"{user_entry}"}}"#
    ));
    let forked = harness.response("4").await;
    assert_eq!(forked.get("success"), Some(&JsonValue::Bool(true)));
    assert_eq!(
        data_str(&forked, "text"),
        Some("hello"),
        "a fork puts the prompt back in the editor"
    );
    assert_eq!(
        data(&forked).get("cancelled"),
        Some(&JsonValue::Bool(false))
    );

    harness.send(r#"{"id":"5","type":"clone"}"#);
    let cloned = harness.response("5").await;
    assert_eq!(cloned.get("success"), Some(&JsonValue::Bool(true)));
    assert_eq!(
        data(&cloned).get("cancelled"),
        Some(&JsonValue::Bool(false)),
        "a clone at the leaf is accepted"
    );
    assert_eq!(
        data(&cloned).get("text"),
        None,
        "a clone restores nothing to the editor"
    );

    assert_eq!(harness.finish().await, 0);
}

/// The failure envelope every command that can fail now answers, in the mode itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_command_answers_success_false() {
    let cases = [
        (
            "c1",
            r#"{"id":"c1","type":"compact"}"#,
            "compact",
            "compact refused",
        ),
        (
            "c2",
            r#"{"id":"c2","type":"bash","command":"ls"}"#,
            "bash",
            "bash refused",
        ),
        (
            "c3",
            r#"{"id":"c3","type":"cycle_model"}"#,
            "cycle_model",
            "cycle_model refused",
        ),
        (
            "c4",
            r#"{"id":"c4","type":"export_html"}"#,
            "export_html",
            "export_html refused",
        ),
        (
            "c5",
            r#"{"id":"c5","type":"new_session"}"#,
            "new_session",
            "new_session refused",
        ),
        (
            "c6",
            r#"{"id":"c6","type":"fork","entryId":"e1"}"#,
            "fork",
            "fork refused",
        ),
        (
            "c7",
            r#"{"id":"c7","type":"switch_session","sessionPath":"/tmp/s.jsonl"}"#,
            "switch_session",
            "switch_session refused",
        ),
    ];

    let session: Arc<dyn RpcSession> = Arc::new(RefusingSession);
    let host: Arc<dyn RpcHost> = Arc::new(RefusingHost { session });
    let input = ScriptedInput::default();
    for (_, line, _, _) in &cases {
        input.push(line);
    }
    input.close();
    let output = Arc::new(RecordingOutput::default());
    let task_output: Arc<dyn ModeOutput> = Arc::clone(&output) as Arc<dyn ModeOutput>;
    let ui = Arc::new(ExtensionUi::new(Arc::clone(&task_output)));
    run_rpc_mode(host, &input, task_output, ui).await;

    for (id, _, command, error) in cases {
        let response = output
            .lines()
            .into_iter()
            .map(|line| JsonValue::parse(&line).expect("a response line"))
            .find(|value| value.get("id").and_then(JsonValue::as_str) == Some(id))
            .unwrap_or_else(|| panic!("no response for {command}"));
        assert_eq!(
            response.get("type").and_then(JsonValue::as_str),
            Some("response")
        );
        assert_eq!(
            response.get("command").and_then(JsonValue::as_str),
            Some(command)
        );
        assert_eq!(
            response.get("success"),
            Some(&JsonValue::Bool(false)),
            "{command} answers a failure"
        );
        assert_eq!(
            response.get("error").and_then(JsonValue::as_str),
            Some(error)
        );
        assert_eq!(
            response.get("data"),
            None,
            "{command} answers no data with a failure"
        );
    }
}

/// A session whose every fallible command refuses, naming itself in the message.
struct RefusingSession;

#[async_trait]
impl RpcSession for RefusingSession {
    fn state(&self) -> RpcSessionState {
        RpcSessionState {
            model: JsonValue::Null,
            thinking_level: "off".to_owned(),
            is_streaming: false,
            is_compacting: false,
            steering_mode: "one-at-a-time".to_owned(),
            follow_up_mode: "one-at-a-time".to_owned(),
            session_file: None,
            session_id: "refusing".to_owned(),
            session_name: None,
            auto_compaction_enabled: true,
            message_count: 0,
            pending_message_count: 0,
        }
    }

    fn model_snapshot(&self) -> Vec<JsonValue> {
        Vec::new()
    }

    fn leaf_id(&self) -> Option<String> {
        Some("leaf".to_owned())
    }

    fn entries(&self) -> Vec<JsonValue> {
        Vec::new()
    }

    fn tree(&self) -> Vec<JsonValue> {
        Vec::new()
    }

    fn registered_commands(&self) -> Vec<RpcCommandSource> {
        Vec::new()
    }

    fn prompt_templates(&self) -> Vec<RpcCommandSource> {
        Vec::new()
    }

    fn skills(&self) -> Vec<RpcCommandSource> {
        Vec::new()
    }

    fn messages(&self) -> Vec<JsonValue> {
        Vec::new()
    }

    fn is_idle(&self) -> bool {
        true
    }

    async fn prompt(
        &self,
        _message: &str,
        _images: Option<Vec<JsonValue>>,
        _streaming_behavior: Option<&str>,
        _preflight: Arc<dyn for<'a> Fn(&'a str) + Send + Sync>,
    ) -> Result<(), String> {
        Ok(())
    }

    async fn steer(
        &self,
        _message: &str,
        _images: Option<Vec<JsonValue>>,
    ) -> Result<String, String> {
        Ok("queued".to_owned())
    }

    async fn follow_up(
        &self,
        _message: &str,
        _images: Option<Vec<JsonValue>>,
    ) -> Result<String, String> {
        Ok("queued".to_owned())
    }

    async fn abort(&self) -> Result<(), String> {
        Ok(())
    }

    async fn clear_queue(&self) -> JsonValue {
        JsonValue::Null
    }

    async fn set_model(&self, _model: JsonValue) -> Result<(), String> {
        Ok(())
    }

    async fn cycle_model(&self) -> Result<Option<JsonValue>, String> {
        Err("cycle_model refused".to_owned())
    }

    async fn set_thinking_level(&self, _level: &str) -> Result<(), String> {
        Ok(())
    }

    fn cycle_thinking_level(&self) -> Option<String> {
        None
    }

    fn available_thinking_levels(&self) -> Vec<String> {
        Vec::new()
    }

    fn set_steering_mode(&self, _mode: &str) {}

    fn set_follow_up_mode(&self, _mode: &str) {}

    async fn compact(&self, _custom_instructions: Option<&str>) -> Result<JsonValue, String> {
        Err("compact refused".to_owned())
    }

    fn set_auto_compaction(&self, _enabled: bool) {}

    fn set_auto_retry(&self, _enabled: bool) {}

    fn abort_retry(&self) {}

    async fn execute_bash(
        &self,
        _command: &str,
        _id: Option<&str>,
        _exclude_from_context: bool,
    ) -> Result<JsonValue, String> {
        Err("bash refused".to_owned())
    }

    fn abort_bash(&self) {}

    fn session_stats(&self) -> JsonValue {
        JsonValue::Null
    }

    async fn export_html(&self, _output_path: Option<&str>) -> Result<String, String> {
        Err("export_html refused".to_owned())
    }

    fn last_assistant_text(&self) -> Option<String> {
        None
    }

    fn fork_messages(&self) -> Vec<JsonValue> {
        Vec::new()
    }

    fn set_session_name(&self, _name: &str) {}
}

/// A host whose every replacement refuses.
struct RefusingHost {
    session: Arc<dyn RpcSession>,
}

#[async_trait]
impl RpcHost for RefusingHost {
    fn session(&self) -> Arc<dyn RpcSession> {
        Arc::clone(&self.session)
    }

    async fn new_session(&self, _parent_session: Option<&str>) -> Result<JsonValue, String> {
        Err("new_session refused".to_owned())
    }

    async fn fork(&self, _entry_id: &str, _position: ForkPosition) -> Result<JsonValue, String> {
        Err("fork refused".to_owned())
    }

    async fn switch_session(&self, _session_path: &str) -> Result<JsonValue, String> {
        Err("switch_session refused".to_owned())
    }

    async fn dispose(&self) {}
}

// =============================================================================================
// The transcript's fidelity: entries, the tree and the command list
// =============================================================================================

/// The instant the recorded session's clock starts at, which makes every timestamp predictable.
const RECORDED_AT_MS: f64 = 1_767_225_600_000.0;

/// The agent directory the recorded session claims; no test reads it.
const RECORDED_AGENT_DIR: &str = "/tmp/dpi-rpc-host-agent";

/// A directory for one recorded session, emptied first so a rerun starts clean.
fn recorded_dir(name: &str) -> String {
    let dir =
        std::env::temp_dir().join(format!("dpi-rpc-transcript-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a session directory");
    dir.to_string_lossy().into_owned()
}

/// Moves the recorded session's clock `step` seconds past its start.
fn tick(clock: &FixedSessionClock, step: u64) {
    clock.set_now_ms(RECORDED_AT_MS + (step as f64) * 1000.0);
}

/// The usage block the recorded session attributes to its cache warming.
fn recorded_usage() -> Usage {
    Usage {
        input: JsNumber::new(10.0),
        output: JsNumber::new(2.0),
        ..Usage::default()
    }
}

/// A session file holding one of every entry kind the protocol reports, written by the store.
///
/// The store writes each entry as it is appended, so the file is the transcript `get_entries` must
/// answer with. The clock is pinned, so every id and timestamp is one the assertions can name.
fn recorded_session(dir: &str) -> String {
    let clock = Arc::new(FixedSessionClock::new(RECORDED_AT_MS));
    let manager = SessionManager::create(
        CWD,
        Some(dir),
        NewSessionOptions::default(),
        Arc::clone(&clock) as Arc<dyn SessionClock>,
        host_path_platform(),
        RECORDED_AGENT_DIR,
    );
    let details = || JsonValue::parse(r#"{"note":"detail"}"#).expect("a details object");

    tick(&clock, 0);
    let message = manager.append_agent_message(&AgentMessage::user_text(
        "hello",
        JsNumber::new(RECORDED_AT_MS),
    ));
    tick(&clock, 1);
    manager.append_thinking_level_change("high");
    tick(&clock, 2);
    manager.append_model_change("anthropic", "m");
    tick(&clock, 3);
    manager.append_usage(
        "cache_warm",
        "anthropic",
        "m",
        &recorded_usage(),
        Some("warm"),
    );
    tick(&clock, 4);
    manager
        .append_context_edit(
            &message,
            Some(JsonValue::parse(r#"{"content":"edited"}"#).expect("a replacement")),
        )
        .expect("the message is on the active branch");
    tick(&clock, 5);
    manager.append_compaction(
        "summary",
        Some(message.as_str()),
        1234.5,
        Some(details()),
        Some(true),
        None,
    );
    tick(&clock, 6);
    manager
        .branch_with_summary(
            Some(message.as_str()),
            "forked",
            Some(details()),
            Some(true),
            None,
        )
        .expect("the message exists");
    tick(&clock, 7);
    manager.append_custom_entry("notes", Some(details()));
    tick(&clock, 8);
    manager.append_custom_message_entry(
        "notice",
        MessageContent::Text("injected".to_owned()),
        true,
        None,
    );
    tick(&clock, 9);
    manager
        .append_label_change(&message, Some("first"))
        .expect("the message exists");
    tick(&clock, 10);
    manager
        .append_label_change(&message, Some("renamed"))
        .expect("the message exists");
    tick(&clock, 11);
    manager.append_session_info("recorded");

    manager.session_file().expect("a persisted session")
}

/// A string member of an object.
fn str_of<'a>(value: &'a JsonValue, key: &str) -> Option<&'a str> {
    value.get(key).and_then(JsonValue::as_str)
}

/// An object's keys, in the order the wire writes them.
fn keys_of(value: &JsonValue) -> Vec<&str> {
    value.as_object().expect("an object").keys().collect()
}

/// A numeric member of an object.
fn number_in(value: &JsonValue, key: &str) -> Option<f64> {
    value
        .get(key)
        .and_then(JsonValue::as_number)
        .map(|number| number.get())
}

/// A `data` array member of a response.
fn data_array<'a>(response: &'a JsonValue, key: &str) -> &'a [JsonValue] {
    data(response)
        .get(key)
        .and_then(JsonValue::as_array)
        .expect("a data array")
}

/// One manager entry as the session's entry view, which parses a message and keeps every other kind's
/// id and kind.
fn view_entry(entry: FileSessionEntry) -> Option<SessionEntry> {
    match entry {
        FileSessionEntry::Message { id, message, .. } => {
            serde_json::from_str(&message.to_json_text())
                .ok()
                .map(|message| SessionEntry::Message { id, message })
        }
        other => Some(SessionEntry::Other {
            id: other.id().to_owned(),
            kind: other.kind().to_owned(),
        }),
    }
}

/// The session's store over a real `SessionManager`, as `CliSessionStore` presents it.
///
/// The view it answers is the CLI's: a message parsed, every other kind by id and kind. That is what
/// the transcript's own reader asks of it, and it is enough to prove the store's entries and the
/// file's are the same transcript.
struct ManagerStore(SessionManager);

impl ManagerStore {
    /// Opens `path` as a resumed session does.
    fn open(path: &str, dir: &str) -> Self {
        Self(SessionManager::open(
            path,
            Some(dir),
            None,
            Arc::new(FixedSessionClock::new(RECORDED_AT_MS)) as Arc<dyn SessionClock>,
            host_path_platform(),
        ))
    }
}

impl SessionStore for ManagerStore {
    fn session_id(&self) -> String {
        self.0.session_id()
    }

    fn session_file(&self) -> Option<String> {
        self.0.session_file()
    }

    fn session_name(&self) -> Option<String> {
        self.0.get_session_name()
    }

    fn cwd(&self) -> String {
        self.0.cwd()
    }

    fn branch(&self) -> Vec<SessionEntry> {
        self.entries()
    }

    fn branch_entries(&self) -> Vec<dpi_coding_agent::session_manager::SessionEntry> {
        self.0.branch(None)
    }

    fn entries(&self) -> Vec<SessionEntry> {
        self.0
            .entries()
            .into_iter()
            .filter_map(view_entry)
            .collect()
    }

    fn entry(&self, id: &str) -> Option<SessionEntry> {
        self.0.entry(id).and_then(view_entry)
    }

    fn parent_of(&self, id: &str) -> Option<String> {
        self.0
            .entry(id)
            .and_then(|entry| entry.parent_id().map(str::to_owned))
    }

    fn leaf_id(&self) -> Option<String> {
        self.0.leaf_id()
    }

    fn projection(&self) -> SessionProjection {
        let projection = self.0.build_session_projection();
        SessionProjection {
            messages: projection.messages,
            entries: projection
                .entries
                .into_iter()
                .map(|entry| ProjectedEntry {
                    source_entry_id: entry.source_entry.id().to_owned(),
                    messages: entry.messages,
                })
                .collect(),
        }
    }

    fn append_message(&self, message: AgentMessage) -> String {
        self.0.append_agent_message(&message)
    }

    fn append_custom_message(
        &self,
        custom_type: &str,
        content: MessageContent,
        display: bool,
        details: Option<JsonValue>,
    ) -> String {
        self.0
            .append_custom_message_entry(custom_type, content, display, details)
    }

    fn append_custom_entry(&self, custom_type: &str, data: Option<JsonValue>) -> String {
        self.0.append_custom_entry(custom_type, data)
    }

    fn append_context_edit(&self, target_id: &str, replacement: Option<JsonValue>) -> String {
        self.0
            .append_context_edit(target_id, replacement)
            .unwrap_or_default()
    }

    fn append_compaction(
        &self,
        summary: &str,
        first_kept_entry_id: &str,
        tokens_before: f64,
        details: Option<JsonValue>,
        from_extension: bool,
        usage: Option<Usage>,
    ) -> String {
        self.0.append_compaction(
            summary,
            Some(first_kept_entry_id),
            tokens_before,
            details,
            Some(from_extension),
            usage.as_ref(),
        )
    }

    fn append_model_change(&self, provider: &str, model_id: &str) -> String {
        self.0.append_model_change(provider, model_id)
    }

    fn append_thinking_level_change(&self, level: ModelThinkingLevel) -> String {
        self.0
            .append_thinking_level_change(dpi_ai::models::thinking_level_name(level))
    }

    fn append_session_info(&self, name: &str) -> String {
        self.0.append_session_info(name)
    }

    fn append_label_change(&self, entry_id: &str, label: &str) -> String {
        self.0
            .append_label_change(entry_id, Some(label))
            .unwrap_or_default()
    }

    fn branch_with_summary(
        &self,
        new_leaf: Option<&str>,
        summary: &str,
        details: Option<JsonValue>,
        from_extension: bool,
        usage: Option<Usage>,
    ) -> String {
        self.0
            .branch_with_summary(
                new_leaf,
                summary,
                details,
                Some(from_extension),
                usage.as_ref(),
            )
            .unwrap_or_default()
    }

    fn branch_to(&self, entry_id: &str) {
        let _ = self.0.branch_to(entry_id);
    }

    fn reset_leaf(&self) {
        self.0.reset_leaf();
    }

    fn fork_for_preview(&self) -> Option<Box<dyn SessionStore>> {
        None
    }
}

/// Resources with one skill and one prompt template, for the command list's provenance.
struct CommandResources {
    skill: Skill,
}

impl CommandResources {
    fn new() -> Arc<Self> {
        let dir = recorded_dir("resources");
        let file = format!("{dir}/review.md");
        std::fs::write(&file, "review the change").expect("a skill file");
        Arc::new(Self {
            skill: Skill {
                name: "review".to_owned(),
                description: "review a change".to_owned(),
                file_path: file,
                base_dir: dir,
                source_info: None,
            },
        })
    }
}

impl ResourceProvider for CommandResources {
    fn system_prompt(&self) -> Option<String> {
        None
    }

    fn append_system_prompt(&self) -> Vec<String> {
        Vec::new()
    }

    fn skills(&self) -> Vec<Skill> {
        vec![self.skill.clone()]
    }

    fn context_files(&self) -> Vec<ContextFile> {
        Vec::new()
    }

    fn prompt_templates(&self) -> Vec<PromptTemplate> {
        vec![PromptTemplate {
            name: "fix".to_owned(),
            description: "fix a bug".to_owned(),
            content: "Fix $ARGUMENTS".to_owned(),
            source_info: None,
        }]
    }

    fn reload(&self) {}
}

#[test]
fn the_transcript_keeps_every_member_the_session_view_drops() {
    let dir = recorded_dir("projection");
    let path = recorded_session(&dir);
    let transcript =
        SessionTranscript::read(&path, host_path_platform()).expect("the file is a session");
    let entries = transcript.entries_json();

    let kinds: Vec<&str> = entries
        .iter()
        .map(|entry| str_of(entry, "type").unwrap_or_default())
        .collect();
    assert_eq!(
        kinds,
        vec![
            "message",
            "thinking_level_change",
            "model_change",
            "usage",
            "context_edit",
            "compaction",
            "branch_summary",
            "custom",
            "custom_message",
            "label",
            "label",
            "session_info",
        ]
    );

    // Every entry carries the file's timestamp, which the session's entry view does not keep.
    let timestamps: Vec<&str> = entries
        .iter()
        .map(|entry| str_of(entry, "timestamp").expect("a timestamp"))
        .collect();
    assert_eq!(
        timestamps,
        vec![
            "2026-01-01T00:00:00.000Z",
            "2026-01-01T00:00:01.000Z",
            "2026-01-01T00:00:02.000Z",
            "2026-01-01T00:00:03.000Z",
            "2026-01-01T00:00:04.000Z",
            "2026-01-01T00:00:05.000Z",
            "2026-01-01T00:00:06.000Z",
            "2026-01-01T00:00:07.000Z",
            "2026-01-01T00:00:08.000Z",
            "2026-01-01T00:00:09.000Z",
            "2026-01-01T00:00:10.000Z",
            "2026-01-01T00:00:11.000Z",
        ]
    );

    let message_id = str_of(&entries[0], "id").expect("an id");
    assert_eq!(entries[0].get("parentId"), Some(&JsonValue::Null));

    // The compaction boundary: the original's member order, including the first kept entry and the
    // token count the view drops.
    let compaction = &entries[5];
    assert_eq!(
        keys_of(compaction),
        vec![
            "type",
            "id",
            "parentId",
            "timestamp",
            "summary",
            "firstKeptEntryId",
            "tokensBefore",
            "details",
            "fromHook",
        ]
    );
    assert_eq!(str_of(compaction, "firstKeptEntryId"), Some(message_id));
    assert_eq!(number_in(compaction, "tokensBefore"), Some(1234.5));
    assert_eq!(compaction.get("fromHook"), Some(&JsonValue::Bool(true)));
    assert_eq!(
        compaction
            .get("details")
            .and_then(|details| str_of(details, "note")),
        Some("detail")
    );

    // The branch summary names the branch it replaced, which the view drops too.
    let branch = &entries[6];
    assert_eq!(
        keys_of(branch),
        vec![
            "type",
            "id",
            "parentId",
            "timestamp",
            "fromId",
            "summary",
            "details",
            "fromHook",
        ]
    );
    assert_eq!(
        str_of(branch, "fromId"),
        Some(str_of(compaction, "id").expect("an id")),
        "the summary replaces the compaction's tip"
    );

    // The usage entry keeps its category and its note.
    let usage = &entries[3];
    assert_eq!(str_of(usage, "kind"), Some("cache_warm"));
    assert_eq!(str_of(usage, "provider"), Some("anthropic"));
    assert_eq!(str_of(usage, "model"), Some("m"));
    assert_eq!(str_of(usage, "note"), Some("warm"));
    assert_eq!(
        usage
            .get("usage")
            .and_then(|usage| number_in(usage, "input")),
        Some(10.0)
    );

    // The context edit names its target, and the label entry carries the newest label.
    assert_eq!(str_of(&entries[4], "targetId"), Some(message_id));
    assert_eq!(str_of(&entries[10], "label"), Some("renamed"));
    assert_eq!(str_of(&entries[10], "targetId"), Some(message_id));

    // The tree's node carries the resolved label and its timestamp, which no entry holds.
    let tree = transcript.tree_json();
    assert_eq!(tree.len(), 1, "one root: the user message");
    let root = &tree[0];
    assert_eq!(
        keys_of(root),
        vec!["entry", "children", "label", "labelTimestamp"]
    );
    assert_eq!(str_of(root, "label"), Some("renamed"));
    assert_eq!(
        str_of(root, "labelTimestamp"),
        Some("2026-01-01T00:00:10.000Z")
    );
    let children = root
        .get("children")
        .and_then(JsonValue::as_array)
        .expect("children");
    let child_kinds: Vec<&str> = children
        .iter()
        .map(|child| {
            child
                .get("entry")
                .and_then(|entry| str_of(entry, "type"))
                .unwrap_or_default()
        })
        .collect();
    assert_eq!(
        child_kinds,
        vec!["thinking_level_change", "branch_summary"],
        "the branch summary is a second child of the message"
    );
    let unlabelled = children[0].as_object().expect("a node");
    assert_eq!(
        unlabelled.keys().collect::<Vec<_>>(),
        vec!["entry", "children"],
        "an unlabelled node omits the members the original leaves undefined"
    );
}

#[test]
fn the_transcript_keeps_a_payloads_member_order() {
    let dir = recorded_dir("order");
    let path = format!("{dir}/session.jsonl");
    // A file whose `usage` members are not in the order this build's types spell them. The protocol
    // reports an entry's stored object as the file has it, so the projection must not re-sort it.
    std::fs::write(
        &path,
        concat!(
            r#"{"type":"session","version":3,"id":"s","timestamp":"2026-01-01T00:00:00.000Z","cwd":"/tmp"}"#,
            "\n",
            r#"{"type":"message","id":"e1","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"user","content":"hello","timestamp":0}}"#,
            "\n",
            r#"{"type":"usage","id":"e2","parentId":"e1","timestamp":"2026-01-01T00:00:02.000Z","kind":"k","provider":"p","model":"m","usage":{"totalTokens":12,"input":10,"cost":{"total":0,"input":0}}}"#,
            "\n",
        ),
    )
    .expect("a session file");

    let transcript =
        SessionTranscript::read(&path, host_path_platform()).expect("the file is a session");
    let entries = transcript.entries_json();
    assert_eq!(
        keys_of(&entries[1]),
        vec![
            "type",
            "id",
            "parentId",
            "timestamp",
            "kind",
            "provider",
            "model",
            "usage",
        ]
    );
    let usage = entries[1].get("usage").expect("a usage block");
    assert_eq!(keys_of(usage), vec!["totalTokens", "input", "cost"]);
    assert_eq!(
        keys_of(usage.get("cost").expect("a cost block")),
        vec!["total", "input"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_entries_and_get_tree_report_the_session_file() {
    let dir = recorded_dir("rpc");
    let path = recorded_session(&dir);
    let store: Arc<dyn SessionStore> = Arc::new(ManagerStore::open(&path, &dir));
    let harness = Harness::start_over(Vec::new(), store);

    harness.send(r#"{"id":"1","type":"get_entries"}"#);
    let response = harness.response("1").await;
    let entries = data_array(&response, "entries");
    assert_eq!(entries.len(), 12);
    assert!(
        entries
            .iter()
            .all(|entry| str_of(entry, "timestamp").is_some()),
        "every entry carries the file's timestamp: {entries:?}"
    );
    let message_id = str_of(&entries[0], "id").expect("an id");
    assert_eq!(
        str_of(&entries[5], "firstKeptEntryId"),
        Some(message_id),
        "the compaction keeps the user message"
    );
    assert_eq!(number_in(&entries[5], "tokensBefore"), Some(1234.5));
    assert_eq!(
        str_of(&entries[6], "fromId"),
        Some(str_of(&entries[5], "id").expect("an id"))
    );
    assert_eq!(str_of(&entries[3], "kind"), Some("cache_warm"));
    assert_eq!(
        data(&response).get("leafId").and_then(JsonValue::as_str),
        Some(str_of(&entries[11], "id").expect("an id")),
        "the leaf is the last entry"
    );

    harness.send(r#"{"id":"2","type":"get_tree"}"#);
    let response = harness.response("2").await;
    let tree = data_array(&response, "tree");
    assert_eq!(tree.len(), 1);
    assert_eq!(str_of(&tree[0], "label"), Some("renamed"));

    assert_eq!(harness.finish().await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_the_file_cannot_account_for_reports_its_view() {
    let dir = recorded_dir("fallback");
    let path = recorded_session(&dir);
    // A store that has appended one message the file does not hold. The transcript must not report
    // the file's entries as this session's: they are not the session's own.
    let store = RpcStore::at(&path);
    store.push(SessionEntry::Message {
        id: "view-only".to_owned(),
        message: AgentMessage::user_text("hi", JsNumber::new(0.0)),
    });
    let harness = Harness::start_over(Vec::new(), Arc::clone(&store) as Arc<dyn SessionStore>);

    harness.send(r#"{"id":"1","type":"get_entries"}"#);
    let response = harness.response("1").await;
    let entries = data_array(&response, "entries");
    assert_eq!(
        entries.len(),
        1,
        "the view's one entry, not the file's twelve"
    );
    assert_eq!(str_of(&entries[0], "id"), Some("view-only"));
    assert_eq!(str_of(&entries[0], "type"), Some("message"));
    assert_eq!(
        entries[0].get("timestamp"),
        None,
        "the view cannot answer a timestamp, which is why the file is read"
    );

    harness.send(r#"{"id":"2","type":"get_tree"}"#);
    let response = harness.response("2").await;
    let tree = data_array(&response, "tree");
    assert_eq!(tree.len(), 1);
    assert_eq!(
        tree[0]
            .as_object()
            .expect("a node")
            .keys()
            .collect::<Vec<_>>(),
        vec!["entry", "children"]
    );

    assert_eq!(harness.finish().await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_commands_reports_each_command_source() {
    let resources = CommandResources::new();
    let skill_file = resources.skill.file_path.clone();
    let skill_dir = resources.skill.base_dir.clone();
    let harness = Harness::start_with_resources(Vec::new(), resources as Arc<dyn ResourceProvider>);

    harness.send(r#"{"id":"1","type":"get_commands"}"#);
    let response = harness.response("1").await;
    let commands = data_array(&response, "commands");
    let sources: Vec<&str> = commands
        .iter()
        .map(|command| str_of(command, "source").unwrap_or_default())
        .collect();
    assert_eq!(sources, vec!["extension", "prompt", "skill"]);

    for command in commands {
        assert_eq!(
            keys_of(command),
            vec!["name", "description", "source", "sourceInfo"],
            "the original's member order"
        );
    }

    // The extension command's provenance is the registering extension's own `SourceInfo`.
    let extension = &commands[0];
    assert_eq!(str_of(extension, "name"), Some("known"));
    let extension_info = extension.get("sourceInfo").expect("provenance");
    assert_eq!(
        str_of(extension_info, "path"),
        Some("<extension:known>"),
        "the command's own path, not one the host builds from its name"
    );
    assert_eq!(str_of(extension_info, "source"), Some("test"));

    // A skill's provenance is its file and the directory its references resolve against.
    let skill = &commands[2];
    assert_eq!(str_of(skill, "name"), Some("skill:review"));
    let skill_info = skill.get("sourceInfo").expect("provenance");
    assert_eq!(str_of(skill_info, "path"), Some(skill_file.as_str()));
    assert_eq!(str_of(skill_info, "baseDir"), Some(skill_dir.as_str()));

    // A prompt template's provenance is still the seam's placeholder: `seams::PromptTemplate`
    // carries no path, so the resource loader's own `SourceInfo` never reaches this list.
    let template = &commands[1];
    assert_eq!(str_of(template, "name"), Some("fix"));
    assert_eq!(
        str_of(template.get("sourceInfo").expect("provenance"), "path"),
        Some("<prompt:fix>")
    );

    assert_eq!(harness.finish().await, 0);
}
