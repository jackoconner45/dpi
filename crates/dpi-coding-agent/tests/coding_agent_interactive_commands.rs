// The slash-command surface, asserted headlessly over a scripted transport.
//
// Every assertion here is about what a user reads or what the host is asked to do: the lines a command
// writes through its sink, the selector it opens, the prompt it forwards, or the session operation it
// requests. No terminal, no provider request and no paid token is involved; the session is the real one
// over `ScriptedProvider`, so a command that needs a transcript (`/copy`) needs a real answer in it.
//
// The driver's mounting of selectors is not covered here. It is TUI code, and these tests pin the contract
// it consumes: which selector, with which search text, and with which message.

mod agent_session_support;

use std::sync::{Arc, Mutex};

use agent_session_support::{
    CannedSummarizer, EchoTool, EmptyResources, MemoryModels, MemorySettings, MemoryStore,
    ScriptedCompactor, ScriptedExtensions, ScriptedProvider, Turn, model,
};
use async_trait::async_trait;
use dpi_agent::{AgentOptions, HostClock, StreamFn};
use dpi_coding_agent::core::agent_session::AgentSession;
use dpi_coding_agent::core::agent_session::config::{
    PromptOptions, PromptOptionsState, ResourceSnapshot, SessionDependencies, SystemPromptBuilder,
};
use dpi_coding_agent::core::agent_session::seams::SessionStore;
use dpi_coding_agent::core::agent_session::tools::ToolDefinition;
use dpi_coding_agent::modes::interactive::commands::{
    self, Clipboard, CommandContext, CommandEnvironment, CommandSink, Dispatch, Frame, HostAction,
    Selector,
};
use dpi_coding_agent::modes::interactive::theme::theme::default_theme;

/// The prompt builder the interactive host installs, reduced to what a command can observe.
struct TestPrompt;

impl SystemPromptBuilder for TestPrompt {
    fn sections(
        &self,
        _options: &PromptOptionsState,
        _resources: &ResourceSnapshot,
    ) -> Vec<(String, String)> {
        vec![("role".to_owned(), "You are a coding assistant.".to_owned())]
    }

    fn render(&self, _options: &PromptOptionsState, _resources: &ResourceSnapshot) -> String {
        "You are a coding assistant.".to_owned()
    }
}

/// What a command wrote, in the order it wrote it.
#[derive(Default)]
struct Recorder {
    lines: Mutex<Vec<(String, String)>>,
    sections: Mutex<Vec<(String, String)>>,
}

impl Recorder {
    fn lines(&self) -> Vec<(String, String)> {
        self.lines.lock().expect("recorder lock").clone()
    }

    fn sections(&self) -> Vec<(String, String)> {
        self.sections.lock().expect("recorder lock").clone()
    }
}

impl CommandSink for Recorder {
    fn status(&self, message: &str) {
        self.lines
            .lock()
            .expect("recorder lock")
            .push(("status".to_owned(), message.to_owned()));
    }

    fn warning(&self, message: &str) {
        self.lines
            .lock()
            .expect("recorder lock")
            .push(("warning".to_owned(), message.to_owned()));
    }

    fn error(&self, message: &str) {
        self.lines
            .lock()
            .expect("recorder lock")
            .push(("error".to_owned(), message.to_owned()));
    }

    fn section(&self, title: &str, body: &str, _frame: Frame) {
        self.sections
            .lock()
            .expect("recorder lock")
            .push((title.to_owned(), body.to_owned()));
    }
}

/// The clipboard `/copy` writes to, and the failure mode a platform without one has.
#[derive(Default)]
struct FakeClipboard {
    copied: Mutex<Vec<String>>,
    fail: bool,
}

#[async_trait]
impl Clipboard for FakeClipboard {
    async fn copy(&self, text: &str) -> Result<(), String> {
        if self.fail {
            return Err("no clipboard available".to_owned());
        }
        self.copied
            .lock()
            .expect("clipboard lock")
            .push(text.to_owned());
        Ok(())
    }
}

/// A session over the scripted transport plus the recorder its commands write to.
struct Fixture {
    session: AgentSession,
    provider: Arc<ScriptedProvider>,
    sink: Recorder,
    clipboard: FakeClipboard,
    agent_dir: String,
}

impl Fixture {
    fn new(turns: Vec<Turn>) -> Self {
        let provider = ScriptedProvider::new(turns);
        let store = MemoryStore::new();
        let model = model(100_000.0, 4_096.0, false);
        let deps = SessionDependencies {
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            settings: MemorySettings::default().shared(),
            models: MemoryModels::new(model.clone()),
            resources: EmptyResources::new(),
            compactor: ScriptedCompactor::new("summary"),
            summarizer: Arc::new(CannedSummarizer),
            extensions: ScriptedExtensions::none(),
            builtin_tools: Arc::new(vec![ToolDefinition::direct(EchoTool::new("echo"))]),
            prompt_builder: Arc::new(TestPrompt),
            exporter: None,
            bug_reporter: None,
            theme_exists: Arc::new(|_| false),
            cache_warmer: None,
            cwd: "/tmp/dpi-commands-test".to_owned(),
            clock: Arc::new(HostClock),
            scoped_models: Vec::new(),
            initial_active_tool_names: Some(vec!["echo".to_owned()]),
            uses_default_tools: false,
            default_tool_modifiers: Vec::new(),
            allowed_tool_names: None,
            excluded_tool_names: None,
            extension_mode: dpi_coding_agent::extensions::ExtensionMode::Tui,
            session_start_reason: dpi_coding_agent::extensions::SessionStartReason::Startup,
            previous_session_file: None,
        };
        let session = AgentSession::create(
            deps,
            AgentOptions {
                stream_fn: Arc::clone(&provider) as Arc<dyn StreamFn>,
                initial_state: dpi_agent::AgentInitialState {
                    model: Some(model),
                    system_prompt: Some(String::new()),
                    ..dpi_agent::AgentInitialState::default()
                },
                ..AgentOptions::default()
            },
        );
        let agent_dir = std::env::temp_dir()
            .join(format!("dpi-commands-agent-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        Self {
            session,
            provider,
            sink: Recorder::default(),
            clipboard: FakeClipboard::default(),
            agent_dir,
        }
    }

    /// Runs one submitted line exactly as the driver does: the same context, the same dispatcher.
    async fn submit(&self, text: &str) -> Dispatch {
        let cwd = self.session.store().cwd();
        let theme = default_theme();
        let environment = CommandEnvironment {
            cwd: &cwd,
            agent_dir: &self.agent_dir,
            app_name: "dpi",
            theme_name: Some("dark".to_owned()),
            terminal_columns: 80,
            terminal_rows: 24,
        };
        let context = CommandContext {
            session: &self.session,
            sink: &self.sink,
            clipboard: &self.clipboard,
            environment: &environment,
            rendered_lines: &["a rendered line".to_owned()],
            theme,
        };
        commands::submit(text, &context).await
    }

    /// Sends one prompt and waits for the turn to settle, so the transcript holds a real answer.
    async fn say(&self, text: &str) {
        self.session
            .prompt(text, PromptOptions::default())
            .await
            .expect("the scripted session accepts the prompt");
        self.session.wait_for_idle().await;
    }
}

#[tokio::test]
async fn name_shows_the_usage_error_then_sets_and_reports_the_name() {
    let fixture = Fixture::new(Vec::new());

    assert_eq!(fixture.submit("/name").await, Dispatch::Done);
    assert_eq!(
        fixture.sink.lines(),
        vec![("warning".to_owned(), "Usage: /name <name>".to_owned())]
    );

    // The scripted store reports a placeholder name, so setting one takes the normalisation branch: the
    // command reports what the store kept, which is exactly the message a real normalisation produces.
    assert_eq!(fixture.submit("/name My session").await, Dispatch::Done);
    let stored = fixture
        .session
        .session_name()
        .expect("the store kept a name");
    assert_eq!(
        fixture.sink.lines().last(),
        Some(&("status".to_owned(), format!("Session name set: {stored}")))
    );
    assert!(
        fixture
            .sink
            .lines()
            .iter()
            .any(|(kind, message)| kind == "warning"
                && message.starts_with("Session name was normalized from \"My session\" to ")),
        "the change is reported when the store rewrites it: {:?}",
        fixture.sink.lines()
    );

    assert_eq!(fixture.submit("/name").await, Dispatch::Done);
    assert_eq!(
        fixture.sink.lines().last(),
        Some(&("status".to_owned(), format!("Session name: {stored}")))
    );
}

#[tokio::test]
async fn session_info_reports_the_in_memory_file_and_its_counts() {
    let fixture = Fixture::new(vec![Turn::Text("answer".to_owned())]);
    fixture.say("hello").await;
    fixture.submit("/session").await;

    let sections = fixture.sink.sections();
    assert_eq!(sections.len(), 1);
    let (title, body) = &sections[0];
    assert_eq!(title, "Session Info");
    assert!(body.contains("File: In-memory"), "{body}");
    assert!(body.contains("ID: memory-session"), "{body}");
    assert!(body.contains("Messages"), "{body}");
    assert!(body.contains("User: 1"), "{body}");
    assert!(body.contains("Assistant: 1"), "{body}");
    assert!(body.contains("Tokens"), "{body}");
}

#[tokio::test]
async fn copy_reports_an_empty_transcript_and_copies_the_last_answer() {
    let fixture = Fixture::new(vec![Turn::Text("the answer".to_owned())]);

    fixture.submit("/copy").await;
    assert_eq!(
        fixture.sink.lines().last(),
        Some(&(
            "error".to_owned(),
            "No agent messages to copy yet.".to_owned()
        ))
    );
    assert!(
        fixture
            .clipboard
            .copied
            .lock()
            .expect("clipboard lock")
            .is_empty()
    );

    fixture.say("hello").await;
    fixture.submit("/copy").await;
    assert_eq!(
        fixture.sink.lines().last(),
        Some(&(
            "status".to_owned(),
            "Copied last agent message to clipboard".to_owned()
        ))
    );
    assert_eq!(
        fixture
            .clipboard
            .copied
            .lock()
            .expect("clipboard lock")
            .as_slice(),
        ["the answer".to_owned()]
    );
}

#[tokio::test]
async fn changelog_and_hotkeys_open_their_titled_blocks() {
    let fixture = Fixture::new(Vec::new());

    fixture.submit("/changelog").await;
    let sections = fixture.sink.sections();
    assert_eq!(sections[0].0, "What's New");
    assert!(!sections[0].1.trim().is_empty());

    fixture.submit("/hotkeys").await;
    let sections = fixture.sink.sections();
    assert_eq!(sections[1].0, "Keyboard Shortcuts");
    let body = &sections[1].1;
    for expected in [
        "**Navigation**",
        "**Editing**",
        "| Key | Action |",
        "/` | Slash commands |",
    ] {
        assert!(body.contains(expected), "{expected} missing from {body}");
    }
}

#[tokio::test]
async fn debug_writes_the_log_beside_the_agent_directory() {
    let fixture = Fixture::new(Vec::new());
    fixture.submit("/debug").await;

    // `/debug` reports through `status_pair`: the confirmation and the path are one two-line status,
    // which is what the original's ThemedText block draws (accent line, muted line, no blank between).
    let lines = fixture.sink.lines();
    assert_eq!(lines[0].0, "status");
    let mut reported = lines[0].1.split('\n');
    assert_eq!(reported.next(), Some("✓ Debug log written"));
    let path = std::path::PathBuf::from(reported.next().expect("the path is the second line"));
    let content = std::fs::read_to_string(&path).expect("the debug log was written");
    assert!(content.contains("Terminal: 80x24"), "{content}");
    assert!(
        content.contains("=== All rendered lines with visible widths ==="),
        "{content}"
    );
    assert!(content.contains("a rendered line"), "{content}");
    assert!(
        content.contains("=== Agent messages (JSONL) ==="),
        "{content}"
    );
    let _ = std::fs::remove_dir_all(&fixture.agent_dir);
}

#[tokio::test]
async fn session_commands_ask_the_host_for_their_operation() {
    let fixture = Fixture::new(Vec::new());

    assert_eq!(
        fixture.submit("/new").await,
        Dispatch::Host(HostAction::New)
    );
    assert_eq!(
        fixture.submit("/clone").await,
        Dispatch::Done,
        "an empty session has nothing to clone"
    );
    assert_eq!(
        fixture.sink.lines().last(),
        Some(&("status".to_owned(), "Nothing to clone yet".to_owned()))
    );
    assert_eq!(
        fixture.submit("/fork").await,
        Dispatch::Done,
        "an empty session has no message to fork from"
    );
    assert_eq!(
        fixture.sink.lines().last(),
        Some(&("status".to_owned(), "No messages to fork from".to_owned()))
    );

    fixture.submit("/import").await;
    assert_eq!(
        fixture.sink.lines().last(),
        Some(&("error".to_owned(), "Usage: /import <path.jsonl>".to_owned()))
    );
    assert_eq!(
        fixture.submit("/import /tmp/session.jsonl").await,
        Dispatch::Host(HostAction::Import {
            path: "/tmp/session.jsonl".to_owned()
        })
    );
}

#[tokio::test]
async fn tree_reports_an_empty_session_and_opens_on_a_used_one() {
    let empty = Fixture::new(Vec::new());
    assert_eq!(empty.submit("/tree").await, Dispatch::Done);
    assert_eq!(
        empty.sink.lines().last(),
        Some(&("status".to_owned(), "No entries in session".to_owned()))
    );

    let used = Fixture::new(vec![Turn::Text("answer".to_owned())]);
    used.say("hello").await;
    assert_eq!(
        used.submit("/tree").await,
        Dispatch::Host(HostAction::Open(Selector::Tree))
    );
    assert_eq!(
        used.submit("/fork").await,
        Dispatch::Host(HostAction::Open(Selector::Fork))
    );
}

#[tokio::test]
async fn model_and_thinking_open_the_selectors_or_apply_the_argument() {
    let fixture = Fixture::new(Vec::new());

    assert_eq!(
        fixture.submit("/model").await,
        Dispatch::Host(HostAction::Open(Selector::Model { search: None }))
    );
    assert_eq!(
        fixture.submit("/model no-such-model").await,
        Dispatch::Host(HostAction::Open(Selector::Model {
            search: Some("no-such-model".to_owned())
        }))
    );
    assert_eq!(
        fixture.submit("/thinking").await,
        Dispatch::Host(HostAction::Open(Selector::Thinking))
    );

    fixture.submit("/thinking nonsense").await;
    let lines = fixture.sink.lines();
    let message = &lines.last().expect("a line").1;
    assert!(
        message.starts_with("Unknown thinking level \"nonsense\". Available levels: "),
        "{message}"
    );
    assert!(message.ends_with('.'), "{message}");
}

#[tokio::test]
async fn the_menus_are_the_open_requests_their_commands_make() {
    let fixture = Fixture::new(Vec::new());
    for (line, selector) in [
        ("/settings", Selector::Settings),
        ("/scoped-models", Selector::ScopedModels),
        ("/resume", Selector::Session),
        ("/logout", Selector::Logout),
        ("/login", Selector::Login { provider: None }),
        (
            "/login openai",
            Selector::Login {
                provider: Some("openai".to_owned()),
            },
        ),
    ] {
        assert_eq!(
            fixture.submit(line).await,
            Dispatch::Host(HostAction::Open(selector)),
            "{line}"
        );
    }
    assert_eq!(
        fixture.submit("/share").await,
        Dispatch::Host(HostAction::Share)
    );
    assert_eq!(
        fixture.submit("/bug a crash").await,
        Dispatch::Host(HostAction::Bug {
            hint: Some("a crash".to_owned()),
        })
    );
}

#[tokio::test]
async fn an_unknown_slash_command_and_plain_text_are_prompts_the_model_receives() {
    let fixture = Fixture::new(vec![
        Turn::Text("first".to_owned()),
        Turn::Text("second".to_owned()),
    ]);

    assert_eq!(
        fixture.submit("/notacommand").await,
        Dispatch::Prompt("/notacommand".to_owned())
    );
    fixture.say("/notacommand").await;
    // `/help` is not a command in the original: it reaches the model like any other unknown line.
    assert_eq!(
        fixture.submit("/help").await,
        Dispatch::Prompt("/help".to_owned())
    );
    fixture.say("/help").await;

    assert_eq!(
        fixture.submit("hello there").await,
        Dispatch::Prompt("hello there".to_owned())
    );
    fixture.say("hello there").await;

    let requests = fixture.provider.requests();
    assert_eq!(requests.len(), 3);
    assert!(
        requests[0]
            .iter()
            .any(|message| message.contains("/notacommand")),
        "the unknown command reached the provider: {:?}",
        requests[0]
    );
    assert!(
        requests[1].iter().any(|message| message.contains("/help")),
        "the removed /help reaches the provider: {:?}",
        requests[1]
    );
    assert!(
        requests[2]
            .iter()
            .any(|message| message.contains("hello there")),
        "the plain prompt reached the provider: {:?}",
        requests[2]
    );
    assert!(
        fixture
            .sink
            .sections()
            .iter()
            .all(|(_, body)| body != "/notacommand"),
        "an unknown command is not reported as a command"
    );
}

#[tokio::test]
async fn an_extension_command_reaches_its_handler_not_the_model() {
    // `/known` is registered by the scripted extension runtime. The interactive dispatcher forwards it
    // as prompt text - it does not keep a copy of the extension's table - and `prompt()` runs the
    // handler and stops there, which is the original's order: built-in, extension, then send as text.
    let fixture = Fixture::new(vec![Turn::Text("must not be requested".to_owned())]);
    assert_eq!(
        fixture.submit("/known an argument").await,
        Dispatch::Prompt("/known an argument".to_owned())
    );
    fixture.say("/known an argument").await;
    assert!(
        fixture.provider.requests().is_empty(),
        "the command's handler ran, so no request went to the provider: {:?}",
        fixture.provider.requests()
    );
    assert!(
        fixture
            .session
            .store()
            .branch()
            .iter()
            .all(|entry| !format!("{entry:?}").contains("an argument")),
        "an executed extension command is not added to the transcript as a user message"
    );
}

#[tokio::test]
async fn quit_and_the_easter_eggs_are_their_own_answers() {
    let fixture = Fixture::new(Vec::new());
    assert_eq!(fixture.submit("/quit").await, Dispatch::Quit);
    assert_eq!(
        fixture.submit("/arminsayshi").await,
        Dispatch::Host(HostAction::EasterEgg(commands::EasterEgg::Armin))
    );
    assert_eq!(
        fixture.submit("/dementedelves").await,
        Dispatch::Host(HostAction::EasterEgg(commands::EasterEgg::DementedElves))
    );
}

#[tokio::test]
async fn reload_refuses_while_a_response_streams() {
    let fixture = Fixture::new(vec![Turn::Text("never arrives".to_owned())]);
    let gate = fixture.provider.hold();
    let prompt = {
        let session = fixture.session.clone();
        tokio::spawn(async move { session.prompt("wait", PromptOptions::default()).await })
    };
    for _ in 0..1000 {
        if fixture.session.is_streaming() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(fixture.session.is_streaming());

    assert_eq!(fixture.submit("/reload").await, Dispatch::Done);
    assert_eq!(
        fixture.sink.lines().last(),
        Some(&(
            "warning".to_owned(),
            "Wait for the current response to finish before reloading.".to_owned()
        ))
    );

    gate.add_permits(4);
    let _ = prompt.await;
    fixture.session.wait_for_idle().await;
    assert_eq!(
        fixture.submit("/reload").await,
        Dispatch::Host(HostAction::Reload)
    );
}

#[tokio::test]
async fn bash_lines_are_commands_and_an_empty_one_is_text() {
    let fixture = Fixture::new(vec![Turn::Text("answer".to_owned())]);

    assert_eq!(
        fixture.submit("!ls -la").await,
        Dispatch::Host(HostAction::Bash {
            command: "ls -la".to_owned(),
            exclude_from_context: false
        })
    );
    assert_eq!(
        fixture.submit("!!ls").await,
        Dispatch::Host(HostAction::Bash {
            command: "ls".to_owned(),
            exclude_from_context: true
        })
    );
    assert_eq!(fixture.submit("!").await, Dispatch::Prompt("!".to_owned()));
}

// ---------------------------------------------------------------------------
// The selectors the command layer asks the host to mount.
//
// Each one is built the way the driver builds it - the same config function, the same callbacks - and
// driven through its own input, so the row text and the value it writes are the component's answers,
// not a re-statement of them.
// ---------------------------------------------------------------------------

use std::cell::RefCell;
use std::rc::Rc;

use dpi_coding_agent::core::footer_data_provider::FooterDataProvider;
use dpi_coding_agent::modes::interactive::components::auth_menu;
use dpi_coding_agent::modes::interactive::components::footer::SessionFooter;
use dpi_coding_agent::modes::interactive::components::managed_tool_status;
use dpi_coding_agent::modes::interactive::components::oauth_selector::{
    AuthSelectorMode, AuthSelectorProvider, OAuthSelectorComponent,
};
use dpi_coding_agent::modes::interactive::components::scoped_models_menu;
use dpi_coding_agent::modes::interactive::components::scoped_models_selector::ScopedModelsSelectorComponent;
use dpi_coding_agent::modes::interactive::components::session_menu;
use dpi_coding_agent::modes::interactive::components::settings_menu::{
    self, SettingsMenuHost, SettingsMenuSettings,
};
use dpi_coding_agent::modes::interactive::components::settings_selector::{
    SettingsSelectorComponent, TuiMode,
};
use dpi_coding_agent::session_manager::SessionInfo;
use dpi_coding_agent::utils::management_http::{
    FetchError, FetchFuture, FetchResponse, ManagementFetch,
};
use dpi_coding_agent::utils::tools_manager::{
    EnsuredTool, HostTarget, Tool, ToolStatusKind, ensure_tool,
};
use dpi_tui::component::Component;
use serde_json::{Value, json};

/// A settings document a test can inspect: the merged view, the global view, and every write.
///
/// `global` is separate from `merged` so the two settings the original reads from the global document
/// only can be exercised: a value present in `merged` and absent from `global` must not be used.
#[derive(Default)]
struct FakeSettings {
    merged: RefCell<Value>,
    global: RefCell<Value>,
    writes: RefCell<Vec<(String, Value)>>,
}

impl FakeSettings {
    fn new(merged: Value, global: Value) -> Self {
        Self {
            merged: RefCell::new(merged),
            global: RefCell::new(global),
            writes: RefCell::new(Vec::new()),
        }
    }

    fn written(&self, path: &str) -> Option<Value> {
        self.writes
            .borrow()
            .iter()
            .rev()
            .find(|(candidate, _)| candidate == path)
            .map(|(_, value)| value.clone())
    }
}

fn lookup(document: &Value, path: &str) -> Option<Value> {
    path.split('.')
        .try_fold(document, |value, key| value.get(key))
        .cloned()
}

fn store_at(document: &mut Value, path: &str, value: Value) {
    let parts: Vec<&str> = path.split('.').collect();
    let (last, parents) = parts.split_last().expect("a path has a segment");
    let mut current = document;
    for part in parents {
        if !current.is_object() {
            *current = json!({});
        }
        current = current
            .as_object_mut()
            .expect("just made an object")
            .entry((*part).to_owned())
            .or_insert_with(|| json!({}));
    }
    if !current.is_object() {
        *current = json!({});
    }
    current
        .as_object_mut()
        .expect("just made an object")
        .insert((*last).to_owned(), value);
}

impl SettingsMenuSettings for FakeSettings {
    fn get(&self, path: &str) -> Option<Value> {
        lookup(&self.merged.borrow(), path)
    }

    fn get_global(&self, path: &str) -> Option<Value> {
        lookup(&self.global.borrow(), path)
    }

    fn set(&self, path: &str, value: Value) -> Result<(), String> {
        self.writes
            .borrow_mut()
            .push((path.to_owned(), value.clone()));
        store_at(&mut self.merged.borrow_mut(), path, value.clone());
        store_at(&mut self.global.borrow_mut(), path, value);
        Ok(())
    }
}

#[derive(Default)]
struct HostLog {
    statuses: RefCell<Vec<String>>,
    changes: std::cell::Cell<usize>,
    closes: std::cell::Cell<usize>,
}

fn menu_host(log: &Rc<HostLog>) -> SettingsMenuHost {
    let status_log = Rc::clone(log);
    let change_log = Rc::clone(log);
    let close_log = Rc::clone(log);
    SettingsMenuHost {
        status: Rc::new(move |message: &str| {
            status_log.statuses.borrow_mut().push(message.to_owned())
        }),
        changed: Rc::new(move || change_log.changes.set(change_log.changes.get() + 1)),
        close: Rc::new(move || close_log.closes.set(close_log.closes.get() + 1)),
    }
}

#[test]
fn the_settings_menu_renders_the_originals_rows_and_writes_its_paths() {
    let fixture = Fixture::new(Vec::new());
    let fake = Rc::new(FakeSettings::new(json!({}), json!({})));
    let store: Rc<dyn SettingsMenuSettings> = fake.clone();
    let log = Rc::new(HostLog::default());

    let config = settings_menu::config(store.as_ref(), &fixture.session, TuiMode::Regular);
    // The getters' fallbacks, before anything is set.
    assert_eq!(config.default_model, "not set");
    // The scripted settings store leaves compaction at its own default.
    assert_eq!(
        config.auto_compact,
        fixture.session.auto_compaction_enabled()
    );
    assert_eq!(config.tree_filter_mode, "default");
    assert_eq!(config.editor_padding_x, 0);
    assert_eq!(config.output_pad, 1);
    assert_eq!(config.autocomplete_max_visible, 5);
    assert_eq!(config.http_idle_timeout_ms, 300_000.0);

    let callbacks = settings_menu::callbacks(store, fixture.session.clone(), menu_host(&log));
    let mut selector = SettingsSelectorComponent::new(config, callbacks);
    let rendered = selector.render(100).join("\n");
    for row in [
        "Auto-compact",
        "Auto-resize images",
        "Editor padding",
        "Autocomplete max items",
    ] {
        assert!(
            rendered.contains(row),
            "{row} missing from the settings rows"
        );
    }

    // The component's own row drives the callback, which is the path the original's list writes. The
    // list scrolls to the selected row, so a row past the first page is rendered once it is selected.
    selector
        .settings_list()
        .borrow_mut()
        .select_item("transport");
    assert!(selector.render(100).join("\n").contains("Transport"));
    selector.handle_input("\r");
    assert_eq!(fake.written("transport"), Some(json!("sse")));

    selector
        .settings_list()
        .borrow_mut()
        .select_item("quiet-startup");
    selector.handle_input("\r");
    assert_eq!(fake.written("quietStartup"), Some(json!(true)));

    selector
        .settings_list()
        .borrow_mut()
        .select_item("editor-padding");
    selector.handle_input("\r");
    assert_eq!(fake.written("editorPaddingX"), Some(json!(1.0)));

    // The HTTP idle timeout reports the label the original shows: after `5 min` comes `disabled`.
    selector
        .settings_list()
        .borrow_mut()
        .select_item("http-idle-timeout");
    selector.handle_input("\r");
    assert_eq!(fake.written("httpIdleTimeoutMs"), Some(json!(0.0)));
    assert_eq!(
        log.statuses.borrow().last().map(String::as_str),
        Some("HTTP idle timeout: disabled")
    );
    assert!(log.changes.get() >= 3);
}

#[test]
fn two_settings_are_read_from_the_global_document_only() {
    let fixture = Fixture::new(Vec::new());
    // Present in the merged view, absent from the global one: neither may take effect.
    let store = FakeSettings::new(
        json!({"cacheWarming": "off", "defaultProjectTrust": "always"}),
        json!({}),
    );
    let config = settings_menu::config(&store, &fixture.session, TuiMode::Regular);
    assert_eq!(
        config.cache_warming_mode,
        dpi_coding_agent::core::cache_warmer::CacheWarmingMode::Idle
    );
    assert_eq!(
        config.default_project_trust,
        dpi_coding_agent::modes::interactive::components::settings_selector::DefaultProjectTrust::Ask
    );

    let global = FakeSettings::new(
        json!({"cacheWarming": "off", "defaultProjectTrust": "always"}),
        json!({"cacheWarming": "off", "defaultProjectTrust": "always"}),
    );
    let config = settings_menu::config(&global, &fixture.session, TuiMode::Regular);
    assert_eq!(
        config.cache_warming_mode,
        dpi_coding_agent::core::cache_warmer::CacheWarmingMode::Off
    );
    assert_eq!(
        config.default_project_trust,
        dpi_coding_agent::modes::interactive::components::settings_selector::DefaultProjectTrust::Always
    );
}

#[test]
fn the_settings_menu_writes_a_notice_key_and_a_validation_that_the_original_clamps() {
    let fixture = Fixture::new(Vec::new());
    let fake = Rc::new(FakeSettings::new(json!({}), json!({})));
    let store: Rc<dyn SettingsMenuSettings> = fake.clone();
    let log = Rc::new(HostLog::default());
    let mut callbacks = settings_menu::callbacks(store, fixture.session.clone(), menu_host(&log));

    (callbacks.on_notice_change)("cacheMisses", true);
    assert_eq!(fake.written("notices.cacheMisses"), Some(json!(true)));

    (callbacks.on_editor_padding_x_change)(2);
    assert_eq!(fake.written("editorPaddingX"), Some(json!(2.0)));

    (callbacks.on_theme_change)("dark");
    assert_eq!(fake.written("theme"), Some(json!("dark")));
}

#[test]
fn the_scoped_models_menu_renders_the_models_and_persists_enabled_models() {
    let fixture = Fixture::new(Vec::new());
    let model = model(100_000.0, 4_096.0, false);
    let id = format!("{}/{}", model.provider.as_str(), model.id);

    let config = scoped_models_menu::config(&fixture.session, Some(vec!["test/*".to_owned()]));
    assert_eq!(
        config.enabled_model_ids,
        Some(vec![format!("{}/{}", model.provider.as_str(), model.id)]),
        "the configured pattern resolves to the model the session offers"
    );
    assert_eq!(config.all_models.len(), 1);
    assert_eq!(
        config.refresh_status.as_deref(),
        Some("Refreshing model catalogs…")
    );

    let selected = Rc::new(RefCell::new(None::<Vec<String>>));
    let saved = Rc::new(RefCell::new(None::<Option<Vec<String>>>));
    let closes = Rc::new(std::cell::Cell::new(0));
    let selection = Rc::clone(&selected);
    let saved_slot = Rc::clone(&saved);
    let close_slot = Rc::clone(&closes);
    let mut callbacks = scoped_models_menu::callbacks(
        config.all_models.clone(),
        scoped_models_menu::ScopedModelsHost {
            on_change: Rc::new(move |enabled| *selection.borrow_mut() = enabled),
            on_persist: Rc::new(move |patterns| *saved_slot.borrow_mut() = Some(patterns)),
            close: Rc::new(move || close_slot.set(close_slot.get() + 1)),
        },
    );
    // The callbacks are what the component invokes; the save persists the patterns.
    (callbacks.on_change)(Some(vec![id.clone()]));
    assert_eq!(*selected.borrow(), Some(vec![id.clone()]));
    // Enabling the only model means "no restriction": the original writes `undefined`.
    (callbacks.on_persist)(Some(vec![id.clone()]));
    assert_eq!(*saved.borrow(), Some(None));
    (callbacks.on_persist)(Some(vec!["test/other".to_owned()]));
    assert_eq!(
        *saved.borrow(),
        Some(Some(vec!["test/other".to_owned()])),
        "an id that no model matches is kept, so the user sees what does nothing"
    );

    // Every model enabled means "no restriction", which the original writes as `undefined`.
    (callbacks.on_persist)(None);
    assert_eq!(*saved.borrow(), Some(None));
    (callbacks.on_cancel)();
    assert_eq!(closes.get(), 1);

    let selector = ScopedModelsSelectorComponent::new(config, callbacks);
    let rendered = selector.render(100).join("\n");
    assert!(rendered.contains("Model Configuration"));
    assert!(
        rendered.contains("test-model"),
        "the row names the model: {rendered}"
    );
}

#[test]
fn the_session_picker_renders_the_listed_sessions_and_returns_the_chosen_path() {
    let session = |id: &str, name: &str, modified: f64| SessionInfo {
        path: format!("/tmp/sessions/{id}.jsonl"),
        id: id.to_owned(),
        cwd: "/tmp/project".to_owned(),
        name: Some(name.to_owned()),
        parent_session_path: None,
        created: "2026-11-28T00:00:00.000Z".to_owned(),
        modified_ms: modified,
        message_count: 3,
        first_message: "hello".to_owned(),
        all_messages_text: "hello answer".to_owned(),
    };
    let lists = session_menu::SessionLists {
        current: vec![
            session("newer", "Second chat", 2_000.0),
            session("older", "First chat", 1_000.0),
        ],
        all: vec![session("other", "Other project", 1_500.0)],
    };
    let chosen = Rc::new(RefCell::new(None::<String>));
    let chosen_slot = Rc::clone(&chosen);
    let mut selector = session_menu::selector(
        lists,
        Some("/tmp/sessions/other.jsonl"),
        dpi_coding_agent::utils::paths::PathPlatform::Posix,
        session_menu::SessionMenuHost {
            on_select: Rc::new(move |path| *chosen_slot.borrow_mut() = Some(path.to_owned())),
            on_cancel: Rc::new(|| {}),
            on_exit: Rc::new(|| {}),
        },
    );
    let rendered = selector.render(100).join("\n");
    for name in ["Second chat", "First chat"] {
        assert!(
            rendered.contains(name),
            "{name} missing from the session list"
        );
    }
    // The newest session is selected first, and Enter resumes it.
    selector.handle_input("\r");
    assert_eq!(
        chosen.borrow().as_deref(),
        Some("/tmp/sessions/newer.jsonl")
    );
}

#[test]
fn the_login_menu_offers_the_originals_auth_type_rows() {
    let account = auth_menu::LoginOption {
        row: AuthSelectorProvider {
            id: "anthropic".to_owned(),
            name: "Anthropic".to_owned(),
            auth_type: dpi_ai::auth::AuthType::OAuth,
            method_name: Some("Anthropic (Claude Pro/Max)".to_owned()),
            status: None,
            subscription: Some(true),
        },
        login_label: None,
    };
    let api_key = auth_menu::LoginOption {
        row: AuthSelectorProvider {
            auth_type: dpi_ai::auth::AuthType::ApiKey,
            method_name: Some("Anthropic API key".to_owned()),
            ..account.row.clone()
        },
        login_label: None,
    };
    let options = vec![account, api_key];
    let dpi_coding_agent::modes::interactive::components::auth_menu::LoginStep::AuthType {
        title,
        choices,
    } = auth_menu::auth_type_step(&options, None)
    else {
        panic!("the top-level login menu is the auth-type menu");
    };
    assert_eq!(title, "Select authentication method:");
    assert_eq!(
        choices
            .iter()
            .map(|choice| choice.label.as_str())
            .collect::<Vec<_>>(),
        ["Sign in with an account", "Sign in with an API key",]
    );

    // The component mounts those labels and hands back the chosen one.
    let labels: Vec<String> = choices.iter().map(|choice| choice.label.clone()).collect();
    let chosen = Rc::new(RefCell::new(None::<String>));
    let chosen_slot = Rc::clone(&chosen);
    let mut selector = dpi_coding_agent::modes::interactive::components::extension_selector::ExtensionSelectorComponent::new(
        &title,
        labels,
        Box::new(move |label| *chosen_slot.borrow_mut() = Some(label.to_owned())),
        Box::new(|| {}),
        dpi_coding_agent::modes::interactive::components::extension_selector::ExtensionSelectorOptions::default(),
    );
    let rendered = selector.render(80).join("\n");
    assert!(rendered.contains("Sign in with an account"));
    assert!(rendered.contains("Sign in with an API key"));
    selector.handle_input("\r");
    assert_eq!(chosen.borrow().as_deref(), Some("Sign in with an account"));

    // Choosing the API-key row moves to the provider picker for that flow only.
    let choice = choices
        .iter()
        .find(|choice| choice.label == "Sign in with an API key")
        .expect("the api-key row");
    let dpi_coding_agent::modes::interactive::components::auth_menu::LoginStep::Providers {
        providers,
        ..
    } = auth_menu::after_auth_type_choice(choice, &options, None)
    else {
        panic!("the API-key choice opens the provider picker");
    };
    assert_eq!(providers.len(), 1);
    assert_eq!(providers[0].auth_type, dpi_ai::auth::AuthType::ApiKey);
}

#[test]
fn the_logout_picker_lists_only_stored_credentials() {
    let credentials = vec![
        dpi_ai::auth::CredentialInfo {
            provider_id: "openai".to_owned(),
            kind: "api_key".to_owned(),
        },
        dpi_ai::auth::CredentialInfo {
            provider_id: "anthropic".to_owned(),
            kind: "oauth".to_owned(),
        },
    ];
    let options = auth_menu::logout_options(credentials, &[]);
    assert_eq!(options.len(), 2);
    assert_eq!(
        options[0].id, "anthropic",
        "names sort, and there is no name here but the id"
    );
    assert_eq!(
        options[0].status,
        Some(
            dpi_coding_agent::modes::interactive::components::oauth_selector::AuthSelectorStatus::Configured {
                kind: dpi_ai::auth::AuthCheckType::OAuth,
                source: Some("stored credential".to_owned()),
            }
        )
    );
    assert_eq!(
        auth_menu::no_stored_credentials(),
        "No stored credentials to remove. /logout only removes credentials saved by /login; environment variables and models.json config are unchanged."
    );

    let chosen = Rc::new(RefCell::new(None::<String>));
    let chosen_slot = Rc::clone(&chosen);
    let mut selector = OAuthSelectorComponent::new(
        AuthSelectorMode::Logout,
        options,
        Box::new(move |provider_id, _| *chosen_slot.borrow_mut() = Some(provider_id.to_owned())),
        Box::new(|| {}),
        None,
    );
    let rendered = selector.render(80).join("\n");
    assert!(rendered.contains("Select provider to logout:"));
    assert!(rendered.contains("anthropic"));
    selector.handle_input("\r");
    assert_eq!(chosen.borrow().as_deref(), Some("anthropic"));
}

#[test]
fn the_logout_messages_name_the_credential_they_removed() {
    let oauth = AuthSelectorProvider {
        id: "anthropic".to_owned(),
        name: "Anthropic".to_owned(),
        auth_type: dpi_ai::auth::AuthType::OAuth,
        method_name: None,
        status: None,
        subscription: None,
    };
    assert_eq!(
        auth_menu::logout_succeeded(&oauth),
        "Logged out of Anthropic"
    );
    let api_key = AuthSelectorProvider {
        auth_type: dpi_ai::auth::AuthType::ApiKey,
        ..oauth
    };
    assert_eq!(
        auth_menu::logout_succeeded(&api_key),
        "Removed stored API key for Anthropic. Environment variables and models.json config are unchanged."
    );
}

/// A transport that must never be asked: offline `ensureTool` returns before any request.
struct NeverFetch;

impl ManagementFetch for NeverFetch {
    fn fetch(
        &self,
        _request: &dpi_coding_agent::utils::management_http::FetchRequest,
        _timeout: Option<u64>,
    ) -> FetchFuture<'_> {
        Box::pin(async {
            Err::<FetchResponse, FetchError>(FetchError::Transport(
                "no network in this test".to_owned(),
            ))
        })
    }
}

#[test]
fn an_offline_missing_tool_renders_the_originals_warning_line() {
    let tools_dir = std::env::temp_dir().join(format!("dpi-managed-{}", std::process::id()));
    std::fs::create_dir_all(&tools_dir).expect("the tools directory");
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
        .block_on(ensure_tool(
            Tool::Fd,
            &NeverFetch,
            &tools_dir,
            &HostTarget::host(),
            true,
            "dpi-test",
            |_| false,
        ));
    let EnsuredTool { statuses, .. } = match result {
        Ok(ensured) => ensured,
        Err(ensured) => ensured,
    };
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].kind, ToolStatusKind::Warning);
    assert_eq!(
        statuses[0].message,
        "fd not found. Offline mode enabled, skipping download."
    );

    let mut started = false;
    let components = managed_tool_status::components(&statuses, &mut started);
    assert!(started);
    assert_eq!(components.len(), 2, "the spacer and the warning");
    assert!(
        components[0]
            .borrow()
            .render(120)
            .iter()
            .all(|line| line.trim().is_empty())
    );
    // The line is the original's text, painted with the warning colour, indented by one cell.
    let theme = dpi_coding_agent::modes::interactive::theme::theme::current_theme();
    assert_eq!(
        components[1].borrow().render(120)[0].trim_end(),
        format!(
            " {}",
            theme.fg(
                "warning",
                "Warning: fd not found. Offline mode enabled, skipping download."
            )
        )
    );
    let _ = std::fs::remove_dir_all(&tools_dir);
}

#[tokio::test]
async fn the_footer_context_figure_comes_from_the_reported_usage() {
    let usage = dpi_ai_core::Usage {
        input: dpi_ai_core::JsNumber::new(12.0),
        output: dpi_ai_core::JsNumber::new(5.0),
        total_tokens: dpi_ai_core::JsNumber::new(17.0),
        ..dpi_ai_core::Usage::zero()
    };
    let fixture = Fixture::new(vec![Turn::TextWithUsage("answer".to_owned(), usage)]);
    fixture.say("hello").await;

    let reported = fixture
        .session
        .context_usage()
        .expect("the model has a context window");
    assert!(
        reported.percent.is_some_and(|percent| percent < 0.1),
        "the figure is derived from the 12-token usage, not a text estimate: {reported:?}"
    );

    let footer = SessionFooter::with_theme(
        fixture.session.clone(),
        Arc::new(FooterDataProvider::new(fixture.session.store().cwd())),
        default_theme().clone().into(),
    );
    let rendered = footer.render(160).join("\n");
    assert!(
        rendered.contains("0.0%"),
        "12 of 100k is 0.0%, not the text estimate: {rendered}"
    );
    assert!(
        !rendered.contains("2.9%"),
        "the estimate is not the answer: {rendered}"
    );
}

#[test]
fn the_resume_command_is_quoted_the_way_the_original_quotes_it() {
    let file = std::env::temp_dir().join(format!("dpi-resume-{}.jsonl", std::process::id()));
    std::fs::write(&file, b"{}").expect("the session file");
    let path = file.to_string_lossy().into_owned();

    assert_eq!(
        dpi_coding_agent::modes::interactive::commands::resume::format_resume_command(
            true,
            Some(&path),
            "/tmp/sessions",
            true,
            "abc-123",
            true,
        ),
        Some("dpi --session abc-123".to_owned()),
        "the default session directory is not named"
    );
    assert_eq!(
        dpi_coding_agent::modes::interactive::commands::resume::format_resume_command(
            true,
            Some(&path),
            "/tmp/my sessions",
            false,
            "abc-123",
            true,
        ),
        Some("dpi --session-dir '/tmp/my sessions' --session abc-123".to_owned()),
        "a directory with a space is single-quoted"
    );
    assert_eq!(
        dpi_coding_agent::modes::interactive::commands::resume::quote_if_needed("it's"),
        "'it'\\''s'"
    );
    assert_eq!(
        dpi_coding_agent::modes::interactive::commands::resume::quote_if_needed(""),
        "''"
    );

    // Not persisted, or not a terminal: no command at all.
    assert_eq!(
        dpi_coding_agent::modes::interactive::commands::resume::format_resume_command(
            false,
            Some(&path),
            "/tmp/sessions",
            true,
            "abc-123",
            true,
        ),
        None
    );
    assert_eq!(
        dpi_coding_agent::modes::interactive::commands::resume::format_resume_command(
            true,
            Some(&path),
            "/tmp/sessions",
            true,
            "abc-123",
            false,
        ),
        None
    );
    let missing = std::env::temp_dir().join("dpi-resume-does-not-exist.jsonl");
    assert_eq!(
        dpi_coding_agent::modes::interactive::commands::resume::format_resume_command(
            true,
            Some(&missing.to_string_lossy()),
            "/tmp/sessions",
            true,
            "abc-123",
            true,
        ),
        None
    );
    let _ = std::fs::remove_file(&file);
}

// ---------------------------------------------------------------------------
// `/share` and `/bug`: the two flows that mount dialogs instead of writing a command's lines.
//
// The driver's mounting is not covered here (it is TUI code). These tests pin what the flows do with
// what the driver hands them: the URL they build, the refusal lines they show, the bundle they write
// and the success lines they leave.
// ---------------------------------------------------------------------------

mod share_and_bug {
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};

    use dpi_ai_core::{JsonObject, JsonValue, ModelThinkingLevel};
    use dpi_coding_agent::core::bug_report::bug_report_archive_file_name;
    use dpi_coding_agent::core::keybindings::{KeybindingsManager, NodePlatform};
    use dpi_coding_agent::modes::interactive::bug_report::{
        BUG_REPORT_CANCELLED, BugReportAction, BugReportAnswer, BugReportDelivery,
        BugReportMetadataInputs, BugReportPrompt, BugReportRun, BugReportSession,
        ExtensionDescription, OFFLINE_UPLOAD_REFUSAL, collect_bug_report_metadata,
        deliver_bug_report,
    };
    use dpi_coding_agent::modes::interactive::components::settings_selector::SessionShareDestination;
    use dpi_coding_agent::modes::interactive::session_share::{
        FlowUi, GhCommands, GistProcessOutput, RADIUS_NOT_CONFIGURED, SessionShareContext,
        format_gist_share_status, share_session,
    };
    use dpi_coding_agent::modes::interactive::tui_renderer::TestDriver;
    use dpi_coding_agent::session_manager::{
        NewSessionOptions, SessionEntry, SessionManager, SystemSessionClock,
    };
    use dpi_coding_agent::utils::paths::PathPlatform;
    use dpi_tui::component::SharedComponent;

    use super::agent_session_support::model;

    /// A temporary directory that lives for the test and is removed at the end.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "dpi-flow-{name}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The flow's editor/transcript side, recording what it was asked to show.
    #[derive(Default)]
    struct FlowRecorder {
        lines: Mutex<Vec<(String, String)>>,
        overlays: Mutex<Vec<String>>,
    }

    impl FlowRecorder {
        fn lines(&self) -> Vec<(String, String)> {
            self.lines.lock().expect("lines lock").clone()
        }

        fn overlays(&self) -> Vec<String> {
            self.overlays.lock().expect("overlay lock").clone()
        }
    }

    impl FlowUi for FlowRecorder {
        fn show(&mut self, _component: SharedComponent) {
            self.overlays
                .lock()
                .expect("overlay lock")
                .push("show".to_owned());
        }

        fn restore_editor(&mut self) {
            self.overlays
                .lock()
                .expect("overlay lock")
                .push("restore".to_owned());
        }

        fn status(&mut self, message: &str) {
            self.lines
                .lock()
                .expect("lines lock")
                .push(("status".to_owned(), message.to_owned()));
        }

        fn error(&mut self, message: &str) {
            self.lines
                .lock()
                .expect("lines lock")
                .push(("error".to_owned(), message.to_owned()));
        }
    }

    /// A `gh` that answers what the test needs, with the original's two refusal lines.
    struct FakeGh {
        auth: Result<(), String>,
        gist: GistProcessOutput,
    }

    impl FakeGh {
        fn logged_in(gist_url: &str) -> Self {
            Self {
                auth: Ok(()),
                gist: GistProcessOutput {
                    stdout: format!("{gist_url}\n"),
                    stderr: String::new(),
                    exit_code: Some(0),
                },
            }
        }

        fn refusing(message: &str) -> Self {
            Self {
                auth: Err(message.to_owned()),
                gist: GistProcessOutput {
                    stdout: String::new(),
                    stderr: "unused".to_owned(),
                    exit_code: Some(1),
                },
            }
        }
    }

    impl GhCommands for FakeGh {
        fn auth_status(&mut self) -> Result<(), String> {
            self.auth.clone()
        }

        fn gist_create(&mut self, _html_file: &Path) -> GistProcessOutput {
            self.gist.clone()
        }
    }

    fn in_memory_session(cwd: &Path) -> SessionManager {
        SessionManager::in_memory(
            &cwd.to_string_lossy(),
            NewSessionOptions::default(),
            None,
            Arc::new(SystemSessionClock),
            PathPlatform::Posix,
        )
    }

    #[test]
    fn the_share_viewer_url_is_the_configured_base_with_the_gist_id() {
        // `DPI_SHARE_VIEWER_URL` is read here as well, so the answer matches whatever the environment
        // asks for rather than a hard-coded host.
        let viewer = dpi_coding_agent::config::get_share_viewer_url("0123456789abcdef");
        let gist = "https://gist.github.com/user/0123456789abcdef";
        let status = format_gist_share_status(&viewer, gist);
        // The links are OSC 8 hyperlinks, so the text between the escapes is the URL itself.
        assert!(status.starts_with("Share URL: "), "{status}");
        assert!(status.contains(&viewer), "{status}");
        assert!(status.contains("\nGist: "), "{status}");
        assert!(status.contains(gist), "{status}");
    }

    #[test]
    fn share_refuses_a_radius_destination_without_a_credential() {
        let dir = TempDir::new("share-radius");
        let manager = in_memory_session(dir.path());
        let mut ui = FlowRecorder::default();
        let mut gh = FakeGh::refusing("gh should not run");
        let mut context = SessionShareContext {
            session_manager: &manager,
            system_prompt: "You are helpful.",
            tools: &[],
            destination: SessionShareDestination::Radius,
            cwd: &dir.path().to_string_lossy(),
            radius_token: None,
            ui: &mut ui,
            gh: &mut gh,
            upload_radius: None,
            export_html: None,
        };
        share_session(&mut context, 1_700_000_000_000.0);
        assert_eq!(
            ui.lines(),
            [("error".to_owned(), RADIUS_NOT_CONFIGURED.to_owned())]
        );
    }

    #[test]
    fn share_refuses_a_gist_when_the_github_cli_is_not_logged_in() {
        let dir = TempDir::new("share-gh");
        let manager = in_memory_session(dir.path());
        let mut ui = FlowRecorder::default();
        let mut gh = FakeGh::refusing("GitHub CLI is not logged in. Run 'gh auth login' first.");
        let mut context = SessionShareContext {
            session_manager: &manager,
            system_prompt: "You are helpful.",
            tools: &[],
            destination: SessionShareDestination::Gist,
            cwd: &dir.path().to_string_lossy(),
            radius_token: None,
            ui: &mut ui,
            gh: &mut gh,
            upload_radius: None,
            export_html: None,
        };
        share_session(&mut context, 1_700_000_000_000.0);
        assert_eq!(
            ui.lines(),
            [(
                "error".to_owned(),
                "GitHub CLI is not logged in. Run 'gh auth login' first.".to_owned()
            )]
        );
    }

    #[test]
    fn share_exports_the_session_then_prints_the_gist_and_viewer_urls() {
        let dir = TempDir::new("share-gist");
        let manager = in_memory_session(dir.path());
        manager.append_message(
            JsonValue::parse(r#"{"role":"user","content":[{"type":"text","text":"hi"}]}"#)
                .expect("message"),
        );
        let gist_url = "https://gist.github.com/user/0123456789abcdef";
        let mut ui = FlowRecorder::default();
        let mut gh = FakeGh::logged_in(gist_url);
        let mut exported: Vec<PathBuf> = Vec::new();
        let mut session_lines: Vec<String> = Vec::new();
        let mut exporter = |path: &Path, theme: Option<&str>| {
            assert_eq!(theme, Some("dark").or(theme));
            exported.push(path.to_path_buf());
            let jsonl = path.with_file_name("session.jsonl");
            session_lines.push(std::fs::read_to_string(&jsonl).map_err(|e| e.to_string())?);
            std::fs::write(path, "<html></html>").map_err(|e| e.to_string())
        };
        let cwd = dir.path().to_string_lossy().into_owned();
        let mut context = SessionShareContext {
            session_manager: &manager,
            system_prompt: "You are helpful.",
            tools: &[],
            destination: SessionShareDestination::Gist,
            cwd: &cwd,
            radius_token: None,
            ui: &mut ui,
            gh: &mut gh,
            upload_radius: None,
            export_html: Some(&mut exporter),
        };
        share_session(&mut context, 1_700_000_000_000.0);

        assert_eq!(exported.len(), 1);
        assert!(exported[0].ends_with("session.html"));
        let jsonl = &session_lines[0];
        assert!(jsonl.contains("\"customType\":\"dpi.share\""), "{jsonl}");
        assert!(
            jsonl.contains("\"systemPrompt\":\"You are helpful.\""),
            "{jsonl}"
        );

        let viewer = dpi_coding_agent::config::get_share_viewer_url("0123456789abcdef");
        let lines = ui.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].0, "status");
        assert!(lines[0].1.starts_with("Share URL: "), "{}", lines[0].1);
        assert!(lines[0].1.contains(&viewer), "{}", lines[0].1);
        assert!(lines[0].1.contains(gist_url));
        // The loader was mounted for the gist and removed again.
        assert_eq!(ui.overlays(), ["show".to_owned(), "restore".to_owned()]);
    }

    fn bug_session(cwd: &Path, offline: bool) -> (BugReportSession, Arc<SessionManager>) {
        let manager = Arc::new(in_memory_session(cwd));
        manager.append_message(
            JsonValue::parse(r#"{"role":"user","content":[{"type":"text","text":"hello"}]}"#)
                .expect("message"),
        );
        manager.append_message(
            JsonValue::parse(
                r#"{"role":"assistant","provider":"openai","model":"m","api":"openai","content":[{"type":"text","text":"hi"}],"stopReason":"error","errorMessage":"500"}"#,
            )
            .expect("message"),
        );
        let session = BugReportSession {
            session_manager: Arc::clone(&manager),
            cwd: cwd.to_path_buf(),
            system_prompt: "You are helpful.".to_owned(),
            tools: Vec::new(),
            session_id: manager.session_id(),
            message_count: 2,
            model: Some(model(100_000.0, 4_096.0, false)),
            provider: None,
            thinking_level: ModelThinkingLevel::Off,
            extensions: Vec::new(),
            extension_errors: Vec::new(),
            global_settings: JsonValue::Object(JsonObject::default()),
            project_settings: JsonValue::Object(JsonObject::default()),
            offline,
        };
        (session, manager)
    }

    fn keybindings() -> Rc<RefCell<KeybindingsManager>> {
        let dir = std::env::temp_dir().join(format!("dpi-flow-keybindings-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        Rc::new(RefCell::new(KeybindingsManager::create(
            NodePlatform::Linux,
            &Default::default(),
            &dir.to_string_lossy(),
        )))
    }

    fn new_run(session: BugReportSession, hint: Option<&str>, now_ms: f64) -> BugReportRun {
        BugReportRun::new(session, hint, keybindings(), None, None, now_ms)
    }

    /// The archive a `Line` named, and its report id.
    fn exported_archive(line: &str, cwd: &Path) -> (PathBuf, String) {
        let mut lines = line.lines();
        let path_line = lines.next().expect("archive line");
        let id_line = lines.next().expect("report id line");
        let path = PathBuf::from(
            path_line
                .strip_prefix("Bug report exported to: ")
                .expect("the export's prefix"),
        );
        let id = id_line
            .strip_prefix("Report ID: ")
            .expect("the report id's prefix");
        assert_eq!(
            path.file_name().unwrap().to_string_lossy(),
            bug_report_archive_file_name(id)
        );
        assert!(path.starts_with(cwd));
        (path, id.to_owned())
    }

    #[test]
    fn bug_report_exports_a_zip_with_the_transcript_and_records_it() {
        let dir = TempDir::new("bug-zip");
        let (session, manager) = bug_session(dir.path(), false);
        let mut run = new_run(session, Some("crash on save"), 1_700_000_000_000.0);

        assert!(matches!(
            run.prompt(),
            Some(BugReportPrompt::Hint {
                title,
                initial: Some(_),
                ..
            }) if title == "Report a bug"
        ));
        let action = run.answer(BugReportAnswer::Hint("crash on save".to_owned()));
        assert!(matches!(
            action,
            BugReportAction::Prompt(BugReportPrompt::Choice { title, .. })
                if title == "Include the session transcript?"
        ));
        let action = run.answer(BugReportAnswer::Choice(
            "Yes, include the transcript".to_owned(),
        ));
        assert!(matches!(
            action,
            BugReportAction::Prompt(BugReportPrompt::Choice { title, options, .. })
                if title == "Bug report" && options == ["Upload Report", "Export as Zip", "Cancel"]
        ));
        let action = run.answer(BugReportAnswer::Choice("Export as Zip".to_owned()));
        let BugReportAction::Line {
            error: false,
            message,
        } = action
        else {
            panic!("expected an exported line");
        };

        let (archive, id) = exported_archive(&message, dir.path());
        assert!(archive.exists(), "{}", archive.display());
        let bytes = std::fs::read(&archive).expect("archive");
        let text = String::from_utf8_lossy(&bytes);
        for name in ["report.json", "diagnostics.json", "session.jsonl"] {
            assert!(text.contains(name), "{name} missing from the archive");
        }

        // The report is recorded as the original records it.
        let record = manager
            .entries()
            .into_iter()
            .find_map(|entry| match entry {
                SessionEntry::Custom {
                    custom_type, data, ..
                } if custom_type == "dpi.bug-report" => data,
                _ => None,
            })
            .expect("the report is recorded");
        assert_eq!(
            record.get("id").and_then(JsonValue::as_str),
            Some(id.as_str())
        );
        assert_eq!(
            record.get("delivery").and_then(JsonValue::as_str),
            Some("zip")
        );
        assert_eq!(
            record.get("sessionIncluded").and_then(JsonValue::as_bool),
            Some(true)
        );
    }

    #[test]
    fn bug_report_attaches_the_summary_and_no_transcript_when_it_is_declined() {
        let dir = TempDir::new("bug-summary");
        let (session, _manager) = bug_session(dir.path(), false);
        let mut run = new_run(session, None, 1_700_000_000_000.0);
        run.answer(BugReportAnswer::Hint(String::new()));
        let action = run.answer(BugReportAnswer::Choice("No".to_owned()));
        match action {
            BugReportAction::Prompt(BugReportPrompt::Choice { title, options, .. }) => {
                assert!(title.starts_with("Attach a summary written by "), "{title}");
                assert_eq!(options, ["Yes, generate a summary", "No"]);
            }
            _ => panic!("expected the summary question"),
        }
        let action = run.answer(BugReportAnswer::Choice(
            "Yes, generate a summary".to_owned(),
        ));
        assert!(matches!(
            action,
            BugReportAction::Prompt(BugReportPrompt::Choice { title, .. })
                if title == "Bug report"
        ));
        let action = run.answer(BugReportAnswer::Choice("Export as Zip".to_owned()));
        assert!(matches!(action, BugReportAction::Summarize { hint: None }));
        let action = run.apply_summary(Ok("## What went wrong\nBad output.".to_owned()));
        let BugReportAction::Line {
            error: false,
            message,
        } = action
        else {
            panic!("expected an exported line");
        };
        let (archive, _id) = exported_archive(&message, dir.path());
        let text = String::from_utf8_lossy(&std::fs::read(&archive).expect("archive")).into_owned();
        assert!(text.contains("summary.md"));
        assert!(!text.contains("session.jsonl"));
    }

    #[test]
    fn bug_report_refuses_an_upload_while_offline() {
        let dir = TempDir::new("bug-offline");
        let (session, _manager) = bug_session(dir.path(), true);
        let mut run = new_run(session, None, 1_700_000_000_000.0);
        run.answer(BugReportAnswer::Hint(String::new()));
        run.answer(BugReportAnswer::Choice(
            "Yes, include the transcript".to_owned(),
        ));
        let action = run.answer(BugReportAnswer::Choice("Upload Report".to_owned()));
        assert!(matches!(
            action,
            BugReportAction::Line { error: true, message } if message == OFFLINE_UPLOAD_REFUSAL
        ));
        // Nothing was written.
        assert_eq!(
            std::fs::read_dir(dir.path()).expect("dir").count(),
            0,
            "an offline refusal writes no archive"
        );
    }

    #[test]
    fn a_failed_upload_offers_the_zip_and_cancel_cancels_it() {
        let dir = TempDir::new("bug-upload");
        let (session, _manager) = bug_session(dir.path(), false);
        let mut run = new_run(session, None, 1_700_000_000_000.0);
        run.answer(BugReportAnswer::Hint(String::new()));
        run.answer(BugReportAnswer::Choice(
            "Yes, include the transcript".to_owned(),
        ));
        let action = run.answer(BugReportAnswer::Choice("Upload Report".to_owned()));
        match action {
            BugReportAction::Prompt(BugReportPrompt::Choice {
                title,
                options,
                description,
            }) => {
                assert_eq!(title, "Upload failed");
                assert_eq!(options, ["Export as Zip", "Cancel"]);
                assert!(
                    description
                        .expect("description")
                        .contains("Export the report as a zip archive instead?"),
                );
            }
            _ => panic!("expected the upload fallback dialog"),
        }
        let action = run.answer(BugReportAnswer::Choice("Cancel".to_owned()));
        assert!(matches!(
            action,
            BugReportAction::Line { error: false, message } if message == BUG_REPORT_CANCELLED
        ));
    }

    #[test]
    fn delivering_an_upload_without_an_uploader_falls_back_with_the_port_s_own_reason() {
        let dir = TempDir::new("bug-upload-deliver");
        let (session, _manager) = bug_session(dir.path(), false);
        let options = dpi_coding_agent::modes::interactive::bug_report::BugReportOptions {
            hint: None,
            include_session: true,
            include_summary: false,
            delivery: BugReportDelivery::Upload,
        };
        let outcome = deliver_bug_report(&session, &options, None, None, 1_700_000_000_000.0);
        let dpi_coding_agent::modes::interactive::bug_report::BugReportDeliveryOutcome::UploadFailed { failure } = outcome else {
            panic!("expected the upload to be unavailable");
        };
        assert!(failure.contains("not available in this build"), "{failure}");
    }

    #[test]
    fn the_report_metadata_carries_the_originals_sections() {
        let dir = TempDir::new("bug-metadata");
        let (mut session, _manager) = bug_session(dir.path(), false);
        session.extensions = vec![ExtensionDescription {
            path: "/ext/a.ts".to_owned(),
            source: "npm:dpi-ext".to_owned(),
            scope: "project".to_owned(),
            origin: "package".to_owned(),
            hidden: false,
        }];
        session.extension_errors = vec![("/ext/b.ts".to_owned(), "boom".to_owned())];
        let metadata = collect_bug_report_metadata(&BugReportMetadataInputs {
            hint: Some("crash on save"),
            include_session: true,
            include_summary: false,
            id: "0192f0-test",
            created_at: "2026-01-01T00:00:00.000Z",
            session: &session,
        });
        for key in [
            "schemaVersion",
            "id",
            "createdAt",
            "hint",
            "environment",
            "session",
            "model",
            "provider",
            "thinkingLevel",
            "extensions",
            "extensionErrors",
            "settings",
        ] {
            assert!(metadata.get(key).is_some(), "missing {key}");
        }
        assert_eq!(
            metadata.get("id").and_then(JsonValue::as_str),
            Some("0192f0-test")
        );
        assert_eq!(
            metadata
                .get("session")
                .and_then(|value| value.get("id"))
                .and_then(JsonValue::as_str),
            Some(session.session_id.as_str())
        );
        let environment = metadata.get("environment").expect("environment");
        assert_eq!(
            environment.get("version").and_then(JsonValue::as_str),
            Some(dpi_coding_agent::config::MIRRORED_VERSION)
        );
        assert!(
            environment
                .get("platform")
                .and_then(JsonValue::as_str)
                .is_some()
        );
        assert!(environment.get("terminal").is_some());
        let extensions = metadata
            .get("extensions")
            .and_then(JsonValue::as_array)
            .expect("extensions");
        assert_eq!(extensions.len(), 1);
        assert_eq!(
            extensions[0].get("scope").and_then(JsonValue::as_str),
            Some("project")
        );
    }

    /// A manager with one message, so `/share`'s JSONL export has a branch to write.
    fn share_manager(cwd: &Path) -> Arc<SessionManager> {
        let manager = Arc::new(in_memory_session(cwd));
        manager.append_message(
            JsonValue::parse(r#"{"role":"user","content":[{"type":"text","text":"hi"}]}"#)
                .expect("message"),
        );
        manager
    }

    /// The driver mounts `/share` and the flow reaches its refusal, not the old not-wired line.
    #[test]
    fn the_driver_runs_share_and_shows_the_radius_refusal() {
        let dir = TempDir::new("driver-share");
        let agent_dir = dir.path().join("agent");
        let fixture = super::Fixture::new(Vec::new());
        let driver = TestDriver::new(
            fixture.session.clone(),
            &agent_dir.to_string_lossy(),
            Some(r#"{"sessionShareDestination":"radius"}"#),
        );

        driver.run_share(&share_manager(dir.path()));

        let screen = driver.render(120);
        assert!(screen.contains(RADIUS_NOT_CONFIGURED), "screen: {screen}");
        assert!(!screen.contains("not wired"), "screen: {screen}");
        // The refusal is a transcript line and no overlay took the editor's place.
        assert!(!driver.selector_mounted());
        assert!(driver.editor_focused());
    }

    /// The driver mounts `/bug`'s description dialog, then the next question; Ctrl+C restores the
    /// editor.
    #[test]
    fn the_driver_mounts_bug_dialogs_and_cancel_restores_the_editor() {
        let dir = TempDir::new("driver-bug");
        let agent_dir = dir.path().join("agent");
        let fixture = super::Fixture::new(Vec::new());
        let driver = TestDriver::new(fixture.session.clone(), &agent_dir.to_string_lossy(), None);
        let manager = Arc::new(in_memory_session(dir.path()));

        driver.start_bug(&manager, None);
        let screen = driver.render(100);
        assert!(screen.contains("Report a bug"), "screen: {screen}");
        assert!(
            screen.contains("What went wrong? (optional)"),
            "screen: {screen}"
        );
        assert!(driver.selector_mounted());
        assert!(!driver.editor_focused());

        // Enter submits the empty description and the transcript question takes its place.
        driver.handle_input("\r");
        let screen = driver.render(100);
        assert!(
            screen.contains("Include the session transcript?"),
            "screen: {screen}"
        );

        // Ctrl+C is `tui.select.cancel`: the flow reports its cancellation and the editor returns.
        driver.handle_input("\x03");
        let screen = driver.render(100);
        assert!(screen.contains(BUG_REPORT_CANCELLED), "screen: {screen}");
        assert!(!driver.selector_mounted());
        assert!(driver.editor_focused());
    }
}

/// `/scoped-models`' selection reaches the running session, not only the saved settings.
///
/// `showModelsSelector`'s `updateSessionModels` resolves the enabled ids into a cycle list and calls
/// `setScopedModels` on the session it is rendering. That call is made on a cloneable `AgentSession`, so
/// this pins both halves: the menu's rule for which ids mean a restriction, and the session's `&self`
/// setter taking the result. The renderer's dispatch is what calls these two in this order.
#[test]
fn the_scoped_models_selection_replaces_the_running_cycle_list() {
    let fixture = Fixture::new(Vec::new());
    let first = model(100_000.0, 4_096.0, false);
    let mut second = first.clone();
    second.id = "second-model".to_owned();
    second.name = "Second".to_owned();
    let catalogue = vec![first.clone(), second.clone()];
    let first_id = format!("{}/{}", first.provider.as_str(), first.id);
    let second_id = format!("{}/{}", second.provider.as_str(), second.id);

    assert!(
        fixture.session.scoped_models().is_empty(),
        "a fresh session cycles every available model"
    );

    // Every model enabled is no restriction, which the original passes as an empty list.
    let every = vec![first_id.clone(), second_id];
    assert!(
        scoped_models_menu::session_models_for(Some(&every), &catalogue).is_empty(),
        "enabling every model means \"no restriction\""
    );

    // One of two is a restriction: that list becomes the cycle, through the handle's `&self` setter.
    let scoped =
        scoped_models_menu::session_models_for(Some(std::slice::from_ref(&first_id)), &catalogue);
    assert_eq!(
        scoped.len(),
        1,
        "one enabled id out of two restricts the cycle"
    );
    fixture.session.set_scoped_models(scoped);
    let live = fixture.session.scoped_models();
    assert_eq!(live.len(), 1, "the running session holds the new selection");
    assert_eq!(live[0].model.id, first.id);

    // Clearing the selection clears the restriction.
    fixture
        .session
        .set_scoped_models(scoped_models_menu::session_models_for(None, &catalogue));
    assert!(fixture.session.scoped_models().is_empty());
}

/// `ctx.ui` in the interactive host: the statuses and widgets are drawn, and a dialog is answered
/// with the JSON the prelude's `uiDialog` reads back.
mod extension_ui {
    use std::time::Duration;

    use dpi_coding_agent::modes::interactive::extension_ui::{ExtensionUi, FactoryWidget, Widget};
    use dpi_coding_agent::modes::interactive::tui_renderer::TestDriver;

    use super::Fixture;

    fn driver(name: &str) -> TestDriver {
        let agent_dir =
            std::env::temp_dir().join(format!("dpi-extension-ui-{name}-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&agent_dir);
        let fixture = Fixture::new(Vec::new());
        TestDriver::new(fixture.session.clone(), &agent_dir.to_string_lossy(), None)
    }

    #[test]
    fn statuses_and_widgets_are_drawn_around_the_editor() {
        let driver = driver("widgets");
        driver.set_extension_ui(ExtensionUi {
            statuses: vec![("goal".to_owned(), "goal: 2 open".to_owned())],
            widgets: vec![
                Widget {
                    key: "top".to_owned(),
                    lines: vec!["above one".to_owned(), "above two".to_owned()],
                    below: false,
                },
                Widget {
                    key: "bottom".to_owned(),
                    lines: vec!["below one".to_owned()],
                    below: true,
                },
            ],
            ..ExtensionUi::default()
        });

        let screen = driver.render(80);
        assert!(screen.contains("above one"), "screen: {screen}");
        assert!(screen.contains("above two"), "screen: {screen}");
        assert!(screen.contains("below one"), "screen: {screen}");
        // The footer draws the extension status on a line of its own.
        assert!(screen.contains("goal: 2 open"), "screen: {screen}");
        // Above the editor comes before below it.
        let above = screen.find("above one").expect("above widget");
        let below = screen.find("below one").expect("below widget");
        assert!(above < below, "screen: {screen}");
    }

    /// A factory widget is a component this build cannot render. It must draw nothing - no
    /// placeholder, and above all no row taken from the composer, whose borders, `cwd` row and
    /// footer are drawn below it.
    #[test]
    fn a_factory_widget_does_not_take_a_row_from_the_composer() {
        let driver = driver("factory-widget");
        let baseline = driver.render(80);
        driver.set_extension_ui(ExtensionUi {
            factory_widgets: vec![FactoryWidget {
                key: "fleet".to_owned(),
                below: false,
            }],
            ..ExtensionUi::default()
        });
        let with_factory = driver.render(80);
        assert_eq!(
            baseline, with_factory,
            "a factory widget added or removed a row"
        );
        // The composer is still the end of the frame: its bottom border, the cwd row and the footer.
        assert!(with_factory.lines().count() > 3, "{with_factory}");
        assert!(driver.editor_focused());
    }

    #[test]
    fn a_confirm_dialog_records_the_answer_the_prelude_expects() {
        let driver = driver("confirm");
        let answer = driver.mount_dialog(
            "confirm",
            r#"{"title":"Delete it?","message":"2 files","opts":{}}"#,
        );
        let screen = driver.render(80);
        assert!(screen.contains("Delete it?"), "screen: {screen}");
        assert!(driver.selector_mounted());

        driver.handle_input("\r");
        assert_eq!(
            answer.recv_timeout(Duration::from_secs(2)).expect("answer"),
            r#"{"value":true}"#
        );
        assert!(!driver.selector_mounted());
        assert!(driver.editor_focused());
    }

    #[test]
    fn a_select_dialog_cancels_with_the_cancelled_answer() {
        let driver = driver("select");
        let answer = driver.mount_dialog(
            "select",
            r#"{"title":"Pick one","options":["a","b"],"opts":{}}"#,
        );
        let screen = driver.render(80);
        assert!(screen.contains("Pick one"), "screen: {screen}");
        // The arrow and the label are coloured separately, so only the arrow is contiguous.
        assert!(screen.contains("→"), "screen: {screen}");

        driver.handle_input("j");
        driver.handle_input("\r");
        assert_eq!(
            answer.recv_timeout(Duration::from_secs(2)).expect("answer"),
            r#"{"value":"b"}"#
        );

        let cancelled = driver.mount_dialog(
            "select",
            r#"{"title":"Pick one","options":["a","b"],"opts":{}}"#,
        );
        driver.handle_input("\u{3}");
        assert_eq!(
            cancelled
                .recv_timeout(Duration::from_secs(2))
                .expect("answer"),
            r#"{"cancelled":true}"#
        );
    }

    #[test]
    fn an_input_dialog_answers_the_typed_value() {
        let driver = driver("input");
        let answer = driver.mount_dialog(
            "input",
            r#"{"title":"Branch name","placeholder":"feat/x","opts":{}}"#,
        );
        let screen = driver.render(80);
        assert!(screen.contains("Branch name"), "screen: {screen}");

        driver.handle_input("abc");
        driver.handle_input("\r");
        assert_eq!(
            answer.recv_timeout(Duration::from_secs(2)).expect("answer"),
            r#"{"value":"abc"}"#
        );
    }
}
