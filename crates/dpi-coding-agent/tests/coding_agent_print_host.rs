// Print and JSON mode end to end over a scripted transport.
//
// The session, its turn loop, the event stream and the print-mode run are the real ported pieces;
// only the provider is scripted (`ScriptedProvider`, the same double the session's own oracle uses).
// No key, network call or paid token is involved. The assertions are on what a user or a program
// consuming `--mode json` reads: the assistant text, the header line, the event order and the exit
// code.
//
// Two stores appear here. `MemoryStore` is the in-memory transcript the session tests share. `FileStore`
// wraps it and claims a session file, so the header tests exercise the two header paths the host has:
// a written header read back from the file, and a fresh persisted session whose header the host
// reconstructs because the store has not flushed yet.

mod agent_session_support;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;

use agent_session_support::{
    CannedSummarizer, EmptyResources, MemoryModels, MemorySettings, MemoryStore, ScriptedCompactor,
    ScriptedExtensions, ScriptedProvider, Turn, model,
};
use dpi_agent::{AgentMessage, AgentOptions, HostClock, StreamFn};
use dpi_ai_core::{
    AssistantMessage, AssistantMessageEvent, AssistantMessageEventStream, DoneReason, ErrorReason,
    Extra, JsNumber, JsonValue, Model, ModelThinkingLevel, SimpleStreamOptions, StopReason,
    StreamTiming, TextContent, TranscriptContext, Usage,
};
use dpi_coding_agent::core::agent_session::AgentSession;
use dpi_coding_agent::core::agent_session::config::SessionDependencies;
use dpi_coding_agent::core::agent_session::seams::{SessionEntry, SessionProjection, SessionStore};
use dpi_coding_agent::core::agent_session_runtime::{
    AgentSessionRuntime, CreateAgentSessionRuntimeResult, ForkPosition, RuntimeDependencies,
    RuntimeTarget, SessionFactory, SessionTeardown, StartReason, futures_like::CreateRuntimeFuture,
};
use dpi_coding_agent::core::agent_session_services::{
    AgentSessionServices, ExtensionRuntimeQueues, LoadExtensionsResult, ResourceLoader,
};
use dpi_coding_agent::core::model_runtime::{
    ModelRuntime, ModelRuntimeOptions, PassthroughComposer,
};
use dpi_coding_agent::core::sdk::{CreateAgentSessionResult, SessionTargets};
use dpi_coding_agent::extensions::{ExtensionMode, SessionStartReason};
use dpi_coding_agent::messages::MessageContent;
use dpi_coding_agent::modes::print_host::{LivePrintHost, run_with_output};
use dpi_coding_agent::modes::print_mode::{ModeOutput, PrintHost, PrintMode, PrintModeOptions};
use dpi_coding_agent::session_cwd::SessionCwdSource;
use dpi_coding_agent::session_manager::{CURRENT_SESSION_VERSION, SessionHeader};

/// A `ModeOutput` a test reads after the run.
#[derive(Default)]
struct CaptureOutput {
    stdout: Mutex<String>,
    stderr: Mutex<String>,
}

impl CaptureOutput {
    fn stdout(&self) -> String {
        self.stdout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn stderr(&self) -> String {
        self.stderr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl ModeOutput for CaptureOutput {
    fn write(&self, text: &str) {
        self.stdout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_str(text);
    }

    fn error(&self, text: &str) {
        self.stderr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_str(text);
    }
}

/// A transport that fails the way a provider adapter does: one terminal error event, no content.
///
/// This is the shape a request that never reached its server produces in the original: a stream
/// whose last event is `error`, never an empty stream that the loop has to interpret.
struct FailingTransport;

#[async_trait]
impl StreamFn for FailingTransport {
    async fn stream(
        &self,
        model: &Model,
        _context: TranscriptContext,
        _options: SimpleStreamOptions,
    ) -> AssistantMessageEventStream {
        let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
        let mut message = AssistantMessage::pending(
            model.api.clone(),
            model.provider.clone(),
            model.id.clone(),
            JsNumber::new(1.0),
        );
        message.stop_reason = StopReason::Error;
        message.error_message = Some("connection refused".to_owned());
        sender.push(AssistantMessageEvent::Error {
            reason: ErrorReason::Error,
            error: message,
            extra: Extra::new(),
        });
        stream
    }
}

/// A transport built on `dpi_ai::lazy_stream`, whose producer is a spawned task.
///
/// This is the facade's shape: the stream is returned before the request runs, and an event only
/// arrives if the caller's runtime drives the spawned producer. A host that blocks the runtime, or
/// drops the handle before awaiting `prompt`, fails this test.
struct LazyTransport;

#[async_trait]
impl StreamFn for LazyTransport {
    async fn stream(
        &self,
        model: &Model,
        _context: TranscriptContext,
        _options: SimpleStreamOptions,
    ) -> AssistantMessageEventStream {
        let stream_model = model.clone();
        let api = model.api.clone();
        let provider = model.provider.clone();
        let id = model.id.clone();
        dpi_ai::lazy_stream::lazy_stream(
            &stream_model,
            move || async move {
                let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
                let mut message = AssistantMessage::pending(api, provider, id, JsNumber::new(1.0));
                message.content = vec![TextContent::new("from the lazy producer").into()];
                message.stop_reason = StopReason::Stop;
                sender.push(AssistantMessageEvent::Done {
                    reason: DoneReason::Stop,
                    message,
                    extra: Extra::new(),
                });
                Ok(dpi_ai::lazy_stream::LazySource {
                    stream,
                    result: None,
                })
            },
            None,
            None,
            || 1.0,
        )
    }
}

/// The in-memory transcript with a session file claimed, for the header paths.
struct FileStore {
    inner: Arc<MemoryStore>,
    id: String,
    file: String,
}

impl SessionStore for FileStore {
    fn session_id(&self) -> String {
        self.id.clone()
    }

    fn session_file(&self) -> Option<String> {
        Some(self.file.clone())
    }

    fn session_name(&self) -> Option<String> {
        self.inner.session_name()
    }

    fn cwd(&self) -> String {
        self.inner.cwd()
    }

    fn branch(&self) -> Vec<SessionEntry> {
        self.inner.branch()
    }

    fn branch_entries(&self) -> Vec<dpi_coding_agent::session_manager::SessionEntry> {
        self.inner.branch_entries()
    }

    fn entries(&self) -> Vec<SessionEntry> {
        self.inner.entries()
    }

    fn entry(&self, id: &str) -> Option<SessionEntry> {
        self.inner.entry(id)
    }

    fn leaf_id(&self) -> Option<String> {
        self.inner.leaf_id()
    }

    fn projection(&self) -> SessionProjection {
        self.inner.projection()
    }

    fn append_message(&self, message: AgentMessage) -> String {
        self.inner.append_message(message)
    }

    fn append_custom_message(
        &self,
        custom_type: &str,
        content: MessageContent,
        display: bool,
        details: Option<JsonValue>,
    ) -> String {
        self.inner
            .append_custom_message(custom_type, content, display, details)
    }

    fn append_custom_entry(&self, custom_type: &str, data: Option<JsonValue>) -> String {
        self.inner.append_custom_entry(custom_type, data)
    }

    fn append_context_edit(&self, target_id: &str, replacement: Option<JsonValue>) -> String {
        self.inner.append_context_edit(target_id, replacement)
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
        self.inner.append_compaction(
            summary,
            first_kept_entry_id,
            tokens_before,
            details,
            from_extension,
            usage,
        )
    }

    fn append_model_change(&self, provider: &str, model_id: &str) -> String {
        self.inner.append_model_change(provider, model_id)
    }

    fn append_thinking_level_change(&self, level: ModelThinkingLevel) -> String {
        self.inner.append_thinking_level_change(level)
    }

    fn append_session_info(&self, name: &str) -> String {
        self.inner.append_session_info(name)
    }

    fn append_label_change(&self, entry_id: &str, label: &str) -> String {
        self.inner.append_label_change(entry_id, label)
    }

    fn branch_with_summary(
        &self,
        new_leaf: Option<&str>,
        summary: &str,
        details: Option<JsonValue>,
        from_extension: bool,
        usage: Option<Usage>,
    ) -> String {
        self.inner
            .branch_with_summary(new_leaf, summary, details, from_extension, usage)
    }

    fn branch_to(&self, entry_id: &str) {
        self.inner.branch_to(entry_id);
    }

    fn reset_leaf(&self) {
        self.inner.reset_leaf();
    }

    fn fork_for_preview(&self) -> Option<Box<dyn SessionStore>> {
        self.inner.fork_for_preview()
    }
}

/// The session manager's three constructors, answered in memory.
struct MemorySessions;

impl SessionFactory for MemorySessions {
    fn open(
        &self,
        _path: &str,
        _session_dir: Option<&str>,
        _cwd_override: Option<&str>,
    ) -> Result<Arc<dyn SessionTargets>, String> {
        Err("this test does not open a stored session".to_owned())
    }

    fn create(
        &self,
        cwd: &str,
        _session_dir: &str,
        _parent_session: Option<&str>,
    ) -> Result<Arc<dyn SessionTargets>, String> {
        Ok(Arc::new(TestTargets::in_memory(cwd)))
    }

    fn in_memory(&self, cwd: &str, _parent_session: Option<&str>) -> Arc<dyn SessionTargets> {
        Arc::new(TestTargets::in_memory(cwd))
    }
}

/// The store and the two facts a replacement asks it for.
struct TestTargets {
    store: Arc<dyn SessionStore>,
    cwd: String,
    file: Option<String>,
}

impl TestTargets {
    fn in_memory(cwd: &str) -> Self {
        Self {
            store: MemoryStore::new(),
            cwd: cwd.to_owned(),
            file: None,
        }
    }

    fn persisted(cwd: &str, store: Arc<dyn SessionStore>, file: &str) -> Self {
        Self {
            store,
            cwd: cwd.to_owned(),
            file: Some(file.to_owned()),
        }
    }
}

impl SessionCwdSource for TestTargets {
    fn cwd(&self) -> &str {
        &self.cwd
    }

    fn session_file(&self) -> Option<&str> {
        self.file.as_deref()
    }
}

impl SessionTargets for TestTargets {
    fn store(&self) -> &Arc<dyn SessionStore> {
        &self.store
    }

    fn session_dir(&self) -> String {
        String::new()
    }

    fn is_persisted(&self) -> bool {
        self.file.is_some()
    }
}

/// Print mode binds extensions but never invokes a command, so the teardown hooks answer "no".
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

/// The resource-loader answers services need; print mode reads none of them.
struct NoResourceLoader;

impl ResourceLoader for NoResourceLoader {
    fn extensions(&self) -> LoadExtensionsResult {
        LoadExtensionsResult::default()
    }

    fn runtime_queues(&self) -> &Arc<ExtensionRuntimeQueues> {
        static QUEUES: OnceLock<Arc<ExtensionRuntimeQueues>> = OnceLock::new();
        QUEUES.get_or_init(|| Arc::new(ExtensionRuntimeQueues::default()))
    }

    fn reload(&self) -> Result<(), String> {
        Ok(())
    }
}

/// The model runtime services need; it never reaches a provider because the transport is scripted.
fn model_runtime() -> Arc<ModelRuntime> {
    Arc::new(ModelRuntime::build(
        ModelRuntimeOptions::default(),
        "/tmp/dpi-print-host-agent",
        Vec::new(),
        Arc::new(PassthroughComposer),
    ))
}

/// A session over `store` and `transport`.
fn build_session(
    store: Arc<dyn SessionStore>,
    transport: Arc<dyn StreamFn>,
    model: &Model,
    extensions: Arc<ScriptedExtensions>,
) -> AgentSession {
    let mut dependencies = SessionDependencies::new(
        store,
        MemorySettings::default().shared(),
        MemoryModels::new(model.clone()),
        EmptyResources::new(),
        ScriptedCompactor::new("summary"),
        Arc::new(CannedSummarizer),
        extensions,
        Arc::new(HostClock),
    );
    dependencies.cwd = "/tmp/dpi-print-host".to_owned();
    dependencies.extension_mode = ExtensionMode::Print;
    dependencies.session_start_reason = SessionStartReason::Startup;
    AgentSession::create(
        dependencies,
        AgentOptions {
            stream_fn: transport,
            initial_state: dpi_agent::AgentInitialState {
                model: Some(model.clone()),
                system_prompt: Some(String::new()),
                ..dpi_agent::AgentInitialState::default()
            },
            ..AgentOptions::default()
        },
    )
}

/// The services a runtime reports for `cwd`.
fn services(cwd: &str, runtime: Arc<ModelRuntime>) -> AgentSessionServices {
    AgentSessionServices {
        cwd: cwd.to_owned(),
        agent_dir: "/tmp/dpi-print-host-agent".to_owned(),
        model_runtime: runtime,
        settings_manager: MemorySettings::default().shared(),
        resource_loader: Arc::new(NoResourceLoader),
        diagnostics: Vec::new(),
    }
}

/// A runtime over `targets`, whose replacements build a session over the target's store.
fn build_runtime(
    session: AgentSession,
    targets: Arc<dyn SessionTargets>,
    transport: Arc<dyn StreamFn>,
    model: Model,
    extensions: Arc<ScriptedExtensions>,
    runtime: Arc<ModelRuntime>,
    cwd: &str,
) -> Arc<AgentSessionRuntime> {
    let create: Arc<dyn Fn(RuntimeTarget) -> CreateRuntimeFuture + Send + Sync> = {
        let runtime = Arc::clone(&runtime);
        Arc::new(move |target: RuntimeTarget| {
            let store = Arc::clone(target.session_manager.store());
            let target_cwd = target.cwd.clone();
            let transport = Arc::clone(&transport);
            let model = model.clone();
            let extensions = Arc::clone(&extensions);
            let runtime = Arc::clone(&runtime);
            Box::pin(async move {
                let session = build_session(store, transport, &model, extensions);
                Ok(CreateAgentSessionRuntimeResult {
                    result: CreateAgentSessionResult {
                        session,
                        extensions: LoadExtensionsResult::default(),
                        model_fallback_message: None,
                    },
                    services: services(&target_cwd, runtime),
                    diagnostics: Vec::new(),
                })
            })
        })
    };
    let dependencies = Arc::new(RuntimeDependencies {
        sessions: Arc::new(MemorySessions),
        teardown: Arc::new(NoTeardown),
        create_runtime: create,
    });
    Arc::new(AgentSessionRuntime::new(
        session,
        targets,
        services(cwd, runtime),
        dependencies,
        Vec::new(),
        None,
    ))
}

/// A runtime with one scripted session and the provider its replacements reuse.
struct Fixture {
    runtime: Arc<AgentSessionRuntime>,
    provider: Arc<ScriptedProvider>,
    extensions: Arc<ScriptedExtensions>,
}

fn fixture(
    turns: Vec<Turn>,
    store: Arc<dyn SessionStore>,
    targets: Arc<dyn SessionTargets>,
) -> Fixture {
    let provider = ScriptedProvider::new(turns);
    let extensions = ScriptedExtensions::none();
    let model = model(100_000.0, 4_096.0, false);
    let transport = Arc::clone(&provider) as Arc<dyn StreamFn>;
    let session = build_session(
        Arc::clone(&store),
        Arc::clone(&transport),
        &model,
        Arc::clone(&extensions),
    );
    let runtime = build_runtime(
        session,
        targets,
        transport,
        model,
        Arc::clone(&extensions),
        model_runtime(),
        "/tmp/dpi-print-host",
    );
    Fixture {
        runtime,
        provider,
        extensions,
    }
}

/// A runtime over `store` and a caller-supplied transport, for the failure shapes.
fn runtime_with_transport(
    transport: Arc<dyn StreamFn>,
    store: Arc<dyn SessionStore>,
    targets: Arc<dyn SessionTargets>,
) -> Arc<AgentSessionRuntime> {
    let extensions = ScriptedExtensions::none();
    let model = model(100_000.0, 4_096.0, false);
    let session = build_session(
        Arc::clone(&store),
        Arc::clone(&transport),
        &model,
        Arc::clone(&extensions),
    );
    build_runtime(
        session,
        targets,
        transport,
        model,
        extensions,
        model_runtime(),
        "/tmp/dpi-print-host",
    )
}

fn text_options(message: &str) -> PrintModeOptions {
    PrintModeOptions {
        mode: PrintMode::Text,
        messages: Vec::new(),
        initial_message: Some(message.to_owned()),
        initial_images: Vec::new(),
    }
}

fn json_options(message: &str) -> PrintModeOptions {
    PrintModeOptions {
        mode: PrintMode::Json,
        ..text_options(message)
    }
}

/// A per-test directory for the header file.
fn header_dir(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dpi-print-host-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("the test's temp directory is created");
    dir
}

#[tokio::test]
async fn text_mode_writes_the_assistant_text_and_sends_the_prompt() {
    let store = MemoryStore::new();
    let targets = Arc::new(TestTargets::in_memory("/tmp/dpi-print-host"));
    let fixture = fixture(
        vec![Turn::Text("hello from the model".to_owned())],
        Arc::clone(&store) as Arc<dyn SessionStore>,
        targets,
    );
    let output = Arc::new(CaptureOutput::default());
    let exit = run_with_output(
        Arc::clone(&fixture.runtime),
        text_options("hi"),
        output.clone(),
    )
    .await;

    assert_eq!(exit, 0);
    assert_eq!(output.stdout(), "hello from the model\n");
    assert_eq!(output.stderr(), "");

    let requests = fixture.provider.requests();
    assert_eq!(requests.len(), 1, "one prompt means one request");
    assert!(
        requests[0].iter().any(|message| message == "user: hi"),
        "the prompt reached the provider: {requests:?}"
    );
}

#[tokio::test]
async fn text_mode_exits_one_on_a_scripted_error() {
    let store = MemoryStore::new();
    let targets = Arc::new(TestTargets::in_memory("/tmp/dpi-print-host"));
    let fixture = fixture(
        vec![Turn::Error("provider failure".to_owned())],
        Arc::clone(&store) as Arc<dyn SessionStore>,
        targets,
    );
    let output = Arc::new(CaptureOutput::default());
    let exit = run_with_output(
        Arc::clone(&fixture.runtime),
        text_options("hi"),
        output.clone(),
    )
    .await;

    assert_eq!(exit, 1);
    assert_eq!(output.stdout(), "", "a failed stop writes no text");
    assert_eq!(output.stderr(), "provider failure");
}

#[tokio::test]
async fn a_transport_error_is_one_terminal_error_message_not_silence() {
    // Text mode: the failure text is stderr and the exit code is 1.
    let store = MemoryStore::new();
    let targets = Arc::new(TestTargets::in_memory("/tmp/dpi-print-host"));
    let runtime = runtime_with_transport(
        Arc::new(FailingTransport),
        Arc::clone(&store) as Arc<dyn SessionStore>,
        targets,
    );
    let output = Arc::new(CaptureOutput::default());
    let exit = run_with_output(runtime, text_options("hi"), output.clone()).await;
    assert_eq!(exit, 1);
    assert_eq!(output.stdout(), "");
    assert_eq!(output.stderr(), "connection refused");

    // JSON mode: one assistant `message_end` carrying the terminal error, never an empty run.
    let store = MemoryStore::new();
    let targets = Arc::new(TestTargets::in_memory("/tmp/dpi-print-host"));
    let runtime = runtime_with_transport(
        Arc::new(FailingTransport),
        Arc::clone(&store) as Arc<dyn SessionStore>,
        targets,
    );
    let output = Arc::new(CaptureOutput::default());
    let exit = run_with_output(runtime, json_options("hi"), output.clone()).await;
    assert_eq!(
        exit, 0,
        "json mode's exit code is the run's, as the original's is"
    );
    let stdout = output.stdout();
    let values: Vec<serde_json::Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("every JSON-mode line parses"))
        .collect();
    let assistant_ends: Vec<&serde_json::Value> = values
        .iter()
        .filter(|value| value["type"] == "message_end" && value["message"]["role"] == "assistant")
        .collect();
    assert_eq!(assistant_ends.len(), 1, "one terminal assistant message");
    assert_eq!(assistant_ends[0]["message"]["stopReason"], "error");
    assert_eq!(
        assistant_ends[0]["message"]["errorMessage"],
        "connection refused"
    );
}

#[tokio::test]
async fn a_lazy_stream_is_driven_on_the_caller_runtime() {
    let store = MemoryStore::new();
    let targets = Arc::new(TestTargets::in_memory("/tmp/dpi-print-host"));
    let runtime = runtime_with_transport(
        Arc::new(LazyTransport),
        Arc::clone(&store) as Arc<dyn SessionStore>,
        targets,
    );
    let output = Arc::new(CaptureOutput::default());
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        run_with_output(runtime, text_options("hi"), output.clone()),
    )
    .await
    .expect("the spawned producer is polled, so the run does not hang");
    assert_eq!(output.stdout(), "from the lazy producer\n");
    assert_eq!(output.stderr(), "");
}

#[tokio::test]
async fn json_mode_writes_the_header_then_the_events_in_order() {
    let dir = header_dir("written-header");
    // The name encodes a different timestamp than the header, so the first line proves the header was
    // read from the file rather than reconstructed from the name.
    let file = dir.join("2020-01-01T00-00-00-000Z_s1.jsonl");
    let header = SessionHeader {
        version: Some(CURRENT_SESSION_VERSION),
        id: "s1".to_owned(),
        timestamp: "2026-11-28T00:00:00.000Z".to_owned(),
        cwd: "/tmp/dpi-print-host".to_owned(),
        parent_session: None,
    };
    let header_text = header.to_json().to_json_text();
    std::fs::write(&file, format!("{header_text}\n")).expect("the header file is written");
    let path = file.to_string_lossy().into_owned();

    let store: Arc<dyn SessionStore> = Arc::new(FileStore {
        inner: MemoryStore::new(),
        id: "s1".to_owned(),
        file: path.clone(),
    });
    let targets = Arc::new(TestTargets::persisted(
        "/tmp/dpi-print-host",
        Arc::clone(&store),
        &path,
    ));
    let fixture = fixture(vec![Turn::Text("json answer".to_owned())], store, targets);
    let output = Arc::new(CaptureOutput::default());
    let exit = run_with_output(
        Arc::clone(&fixture.runtime),
        json_options("hi"),
        output.clone(),
    )
    .await;

    assert_eq!(exit, 0);
    let stdout = output.stdout();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines[0], header_text, "the header is the first line");

    let types: Vec<String> = lines[1..]
        .iter()
        .map(|line| {
            let value: serde_json::Value =
                serde_json::from_str(line).expect("every event line is JSON");
            value["type"]
                .as_str()
                .expect("an event line has a type")
                .to_owned()
        })
        .collect();
    let position = |tag: &str| {
        types
            .iter()
            .position(|candidate| candidate == tag)
            .unwrap_or_else(|| panic!("{tag} is missing from {types:?}"))
    };
    assert!(
        position("agent_start") < position("message_start"),
        "the run starts before its first message: {types:?}"
    );
    assert!(
        position("message_start") < position("message_end"),
        "a message starts before it ends: {types:?}"
    );
    assert!(
        position("message_end") <= position("agent_end"),
        "the run ends after its messages: {types:?}"
    );
    assert_eq!(output.stderr(), "");
    assert_eq!(
        fixture.extensions.events().first().map(String::as_str),
        Some("session_start"),
        "bind_extensions dispatched session_start before any prompt"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn json_mode_reports_the_provider_usage_on_every_streaming_update() {
    // The provider reports usage only with its final chunk, so every streamed `partial` carries zero
    // usage. The original's `message_update` message is the provider's live `output` object, which the
    // final chunk fills in; `--mode json` therefore reports the final usage on every delta, and its
    // `reasoning` and `cost.totalFromProvider` members are present because the parsed usage sets them.
    let store = MemoryStore::new();
    let targets = Arc::new(TestTargets::in_memory("/tmp/dpi-print-host"));
    let usage: Usage = serde_json::from_str(
        r#"{"input":12,"output":5,"cacheRead":0,"cacheWrite":0,"reasoning":0,"totalTokens":17,
            "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0,
                    "totalFromProvider":false}}"#,
    )
    .expect("a provider usage");
    let fixture = fixture(
        vec![Turn::TextWithUsageAtEnd(
            "streamed answer".to_owned(),
            usage,
        )],
        Arc::clone(&store) as Arc<dyn SessionStore>,
        targets,
    );
    let output = Arc::new(CaptureOutput::default());
    let exit = run_with_output(
        Arc::clone(&fixture.runtime),
        json_options("hi"),
        output.clone(),
    )
    .await;

    assert_eq!(exit, 0);
    let values: Vec<serde_json::Value> = output
        .stdout()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let updates: Vec<&serde_json::Value> = values
        .iter()
        .filter(|value| value["type"] == "message_update")
        .collect();
    assert!(
        updates.len() >= 3,
        "the stream produced updates: {}",
        updates.len()
    );
    for update in &updates {
        assert_eq!(update["usage"]["input"], 12);
        assert_eq!(update["usage"]["output"], 5);
        assert_eq!(update["usage"]["reasoning"], 0);
        assert_eq!(update["usage"]["totalTokens"], 17);
        assert_eq!(update["usage"]["cost"]["totalFromProvider"], false);
        assert_eq!(
            update["usage"], updates[0]["usage"],
            "every update reports the same final usage"
        );
    }
    let end = values
        .iter()
        .rev()
        .find(|value| value["type"] == "message_end" && value["message"]["role"] == "assistant")
        .expect("the assistant message ends");
    assert_eq!(
        updates[0]["usage"], end["message"]["usage"],
        "the streaming usage is the final message's"
    );
}

#[tokio::test]
async fn json_mode_reconstructs_a_header_the_store_has_not_flushed() {
    let dir = header_dir("fresh-header");
    let file = dir.join("2026-11-28T01-02-03-456Z_s1.jsonl");
    let path = file.to_string_lossy().into_owned();
    let store: Arc<dyn SessionStore> = Arc::new(FileStore {
        inner: MemoryStore::new(),
        id: "s1".to_owned(),
        file: path.clone(),
    });
    let targets = Arc::new(TestTargets::persisted(
        "/tmp/dpi-print-host",
        Arc::clone(&store),
        &path,
    ));
    let fixture = fixture(vec![Turn::Text("json answer".to_owned())], store, targets);
    let output = Arc::new(CaptureOutput::default());
    let exit = run_with_output(fixture.runtime, json_options("hi"), output.clone()).await;

    assert_eq!(exit, 0);
    let stdout = output.stdout();
    let first = stdout.lines().next().expect("a header line");
    let value: serde_json::Value = serde_json::from_str(first).expect("the header is JSON");
    assert_eq!(value["type"], "session");
    assert_eq!(value["version"], CURRENT_SESSION_VERSION);
    assert_eq!(value["id"], "s1");
    assert_eq!(value["timestamp"], "2026-11-28T01:02:03.456Z");
    assert_eq!(value["cwd"], "/tmp/dpi-session-test");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn the_host_hands_out_a_live_session_across_a_rebind() {
    let store = MemoryStore::new();
    let targets = Arc::new(TestTargets::in_memory("/tmp/dpi-print-host"));
    let fixture = fixture(
        vec![
            Turn::Text("first answer".to_owned()),
            Turn::Text("second answer".to_owned()),
        ],
        Arc::clone(&store) as Arc<dyn SessionStore>,
        targets,
    );
    let host = LivePrintHost::new(Arc::clone(&fixture.runtime));
    let first = host.session();
    first.prompt("first", &[]).await;
    assert_eq!(first.messages().len(), 2, "user and assistant");

    fixture
        .runtime
        .new_session(None)
        .await
        .expect("the replacement succeeds");
    let second = host.session();
    assert!(
        Arc::ptr_eq(&first, &second),
        "the host hands out one live wrapper"
    );
    assert!(
        second.messages().is_empty(),
        "the wrapper follows the runtime's new session"
    );

    second.prompt("second", &[]).await;
    let requests = fixture.provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1].iter().any(|message| message == "user: second"),
        "the next prompt lands in the new session: {requests:?}"
    );
}
