// The interactive entrypoint's end-to-end test, over a scripted transport.
//
// The session, its event stream, the system prompt and the transcript viewport are the real ported
// pieces; only the provider is replaced, by the same `ScriptedProvider` the session's own oracle uses.
// No key, network call or paid token is involved. The assertions are on what a user would read: the
// rendered transcript, and on what the provider was actually asked (the no-vacuous guard).
//
// The CLI parse path is asserted separately: `--help` and `--version` must be visible to `parse_args`
// before a TUI or a session is constructed.

mod agent_session_support;

use std::sync::Arc;

use agent_session_support::{
    CannedSummarizer, EchoTool, EmptyResources, MemoryModels, MemorySettings, MemoryStore,
    ScriptedCompactor, ScriptedExtensions, ScriptedProvider, Turn, model,
};
use dpi_agent::{AgentOptions, HostClock, StreamFn};
use dpi_ai_core::JsonObject;
use dpi_coding_agent::core::agent_session::config::{
    PromptOptions, PromptOptionsState, ResourceSnapshot, SessionDependencies, SystemPromptBuilder,
};
use dpi_coding_agent::core::agent_session::events::AgentSessionEvent;
use dpi_coding_agent::core::agent_session::seams::SessionStore;
use dpi_coding_agent::core::agent_session::tools::ToolDefinition;
use dpi_coding_agent::core::agent_session::{AgentSession, Subscription};
use dpi_coding_agent::core::footer_data_provider::FooterDataProvider;
use dpi_coding_agent::core::system_prompt::{
    BuildSystemPromptOptions, build_system_prompt, build_system_prompt_sections,
};
use dpi_coding_agent::modes::interactive::chat_viewport::ChatViewport;
use dpi_coding_agent::modes::interactive::components::footer::SessionFooter;
use dpi_coding_agent::modes::interactive::theme::theme::default_theme;
use dpi_tui::component::Component;

/// The prompt builder the interactive host installs: the ported coding prompt.
struct CodingPrompt;

impl SystemPromptBuilder for CodingPrompt {
    fn sections(
        &self,
        _options: &PromptOptionsState,
        _resources: &ResourceSnapshot,
    ) -> Vec<(String, String)> {
        build_system_prompt_sections(
            &BuildSystemPromptOptions {
                selected_tools: Some(vec!["echo".to_owned()]),
                cwd: "/tmp/dpi-interactive-test".to_owned(),
                ..BuildSystemPromptOptions::default()
            },
            "",
        )
        .map(|sections| {
            sections
                .iter_in_property_order()
                .map(|(name, text)| (name.to_owned(), text.clone()))
                .collect()
        })
        .unwrap_or_default()
    }

    fn render(&self, _options: &PromptOptionsState, _resources: &ResourceSnapshot) -> String {
        build_system_prompt(
            &BuildSystemPromptOptions {
                selected_tools: Some(vec!["echo".to_owned()]),
                cwd: "/tmp/dpi-interactive-test".to_owned(),
                ..BuildSystemPromptOptions::default()
            },
            "",
        )
        .expect("a coding prompt builds")
    }
}

/// A session over the scripted transport, plus the channel its events reach the viewport through.
struct Harness {
    session: AgentSession,
    provider: Arc<ScriptedProvider>,
    events: std::sync::mpsc::Receiver<AgentSessionEvent>,
    /// Dropping a subscription unsubscribes it, so this field is load-bearing.
    _subscription: Subscription,
}

impl Harness {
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
            prompt_builder: Arc::new(CodingPrompt),
            exporter: None,
            bug_reporter: None,
            theme_exists: Arc::new(|_| false),
            cache_warmer: None,
            cwd: "/tmp/dpi-interactive-test".to_owned(),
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
        let (sender, events) = std::sync::mpsc::channel();
        let subscription = session.subscribe(move |event: &AgentSessionEvent| {
            let _ = sender.send(event.clone());
        });
        Self {
            session,
            provider,
            events,
            _subscription: subscription,
        }
    }

    /// The host loop's drain: every event the agent published reaches the viewport.
    fn drain(&self, viewport: &mut ChatViewport) -> usize {
        let mut count = 0;
        while let Ok(event) = self.events.try_recv() {
            viewport.on_event(&event);
            count += 1;
        }
        count
    }
}

#[tokio::test]
async fn a_prompt_streams_tool_activity_and_the_final_answer_into_the_transcript() {
    let mut args = JsonObject::new();
    args.insert("text", dpi_ai_core::JsonValue::String("payload".to_owned()));
    let harness = Harness::new(vec![
        Turn::ToolCalls(vec![("call-1".to_owned(), "echo".to_owned(), args)]),
        Turn::Text("streamed answer".to_owned()),
    ]);
    let mut viewport = ChatViewport::new();
    let footer_data = Arc::new(FooterDataProvider::new("/tmp/dpi-session-test"));
    let mut footer = SessionFooter::new(
        harness.session.clone(),
        Arc::clone(&footer_data),
        default_theme(),
    );
    let initial_footer = footer.render(100).join("\n");
    assert!(initial_footer.contains("test-model"));
    assert!(initial_footer.contains("dpi-session-test"));

    let before = viewport.render(80).join("\n");
    harness
        .session
        .prompt("do it", PromptOptions::default())
        .await
        .expect("the session accepts the prompt");
    harness.session.wait_for_idle().await;
    let published = harness.drain(&mut viewport);

    let requests = harness.provider.requests();
    assert_eq!(requests.len(), 2, "one request per scripted turn");
    let system_text = harness
        .session
        .messages()
        .iter()
        .filter_map(|message| match message {
            dpi_agent::AgentMessage::Llm(dpi_ai_core::message::Message::System(system)) => {
                system.sections.clone()
            }
            _ => None,
        })
        .flat_map(|sections| {
            sections
                .iter()
                .map(|(_, text)| text.clone().unwrap_or_default())
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        system_text.contains("You are a coding assistant"),
        "the built system prompt reached the transcript: {system_text}"
    );
    assert!(
        requests[1].iter().any(|message| message.contains("do it")),
        "the user's prompt reached the provider: {:?}",
        requests[1]
    );
    assert!(
        requests[1]
            .iter()
            .any(|message| message.contains("echo:payload")),
        "the tool result reached the next turn: {:?}",
        requests[1]
    );

    // No-vacuous guard: the viewport was empty before the run and published real events during it.
    assert!(before.is_empty(), "the viewport started empty");
    assert!(published > 4, "the run published {published} events");
    let rendered = viewport.render(80).join("\n");
    for expected in ["do it", "streamed answer", "echo", "payload"] {
        assert!(
            rendered.contains(expected),
            "{expected:?} missing from the rendered transcript: {rendered}"
        );
    }
    assert!(!viewport.is_streaming(), "the last answer settled");
    assert_eq!(
        viewport
            .entries()
            .iter()
            .filter(|entry| entry.text() == "do it")
            .count(),
        1
    );
    footer_data.set_extension_status("test", Some("ready"));
    footer.refresh();
    assert!(footer.render(100).join("\n").contains("ready"));
}

#[tokio::test]
async fn queued_steering_is_pending_until_it_reaches_the_transcript() {
    use dpi_coding_agent::core::agent_session::config::StreamingBehavior;

    let harness = Harness::new(vec![Turn::Text("answer".to_owned())]);
    let gate = harness.provider.hold();
    let first = {
        let session = harness.session.clone();
        tokio::spawn(async move { session.prompt("first", PromptOptions::default()).await })
    };
    for _ in 0..1000 {
        if harness.session.is_streaming() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(harness.session.is_streaming());
    harness
        .session
        .prompt(
            "steer next",
            PromptOptions {
                streaming_behavior: Some(StreamingBehavior::Steer),
                ..PromptOptions::default()
            },
        )
        .await
        .expect("steering is queued");

    let mut viewport = ChatViewport::new();
    harness.drain(&mut viewport);
    let pending = viewport
        .pending_children()
        .iter()
        .flat_map(|child| child.borrow().render(80))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(pending.contains("Steering: steer next"));
    assert!(
        !viewport
            .entries()
            .iter()
            .any(|entry| entry.text() == "steer next")
    );

    gate.add_permits(4);
    first.await.expect("prompt task").expect("prompt accepted");
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        harness.session.wait_for_idle(),
    )
    .await
    .expect("session settles");
    harness.drain(&mut viewport);
    assert!(viewport.pending_children().is_empty());
    assert_eq!(
        viewport
            .entries()
            .iter()
            .filter(|entry| entry.text() == "steer next")
            .count(),
        1
    );
}

#[tokio::test]
async fn clearing_the_queue_prevents_later_delivery() {
    use dpi_coding_agent::core::agent_session::config::StreamingBehavior;
    let harness = Harness::new(vec![Turn::Text("answer".to_owned())]);
    let gate = harness.provider.hold();
    let first = {
        let session = harness.session.clone();
        tokio::spawn(async move { session.prompt("first", PromptOptions::default()).await })
    };
    for _ in 0..1000 {
        if harness.session.is_streaming() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(harness.session.is_streaming());
    for (text, behavior) in [
        ("steer", StreamingBehavior::Steer),
        ("later", StreamingBehavior::FollowUp),
    ] {
        harness
            .session
            .prompt(
                text,
                PromptOptions {
                    streaming_behavior: Some(behavior),
                    ..PromptOptions::default()
                },
            )
            .await
            .expect("queued");
    }
    assert_eq!(
        harness.session.clear_queue(),
        (vec!["steer".to_owned()], vec!["later".to_owned()])
    );
    gate.add_permits(2);
    first.await.expect("prompt task").expect("accepted");
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        harness.session.wait_for_idle(),
    )
    .await
    .expect("session settles");
    assert_eq!(harness.provider.requests().len(), 1);
    let mut viewport = ChatViewport::new();
    harness.drain(&mut viewport);
    assert!(viewport.pending_children().is_empty());
    assert!(
        !viewport
            .entries()
            .iter()
            .any(|entry| entry.text() == "steer" || entry.text() == "later")
    );
}

#[tokio::test]
async fn abort_is_rendered_and_stops_the_streamed_turn() {
    let provider = ScriptedProvider::new(vec![Turn::Text("never arrives".to_owned())]);
    // The gate holds the request open so the abort lands while the turn is genuinely in flight.
    let gate = provider.hold();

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
        builtin_tools: Arc::new(Vec::new()),
        prompt_builder: Arc::new(CodingPrompt),
        exporter: None,
        bug_reporter: None,
        theme_exists: Arc::new(|_| false),
        cache_warmer: None,
        cwd: "/tmp/dpi-interactive-test".to_owned(),
        clock: Arc::new(HostClock),
        scoped_models: Vec::new(),
        initial_active_tool_names: Some(Vec::new()),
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
    let (sender, events) = std::sync::mpsc::channel();
    let subscription = session.subscribe(move |event: &AgentSessionEvent| {
        let _ = sender.send(event.clone());
    });

    let prompt = {
        let session = session.clone();
        tokio::spawn(async move { session.prompt("wait", PromptOptions::default()).await })
    };
    for _ in 0..1000 {
        if !session.is_idle() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(!session.is_idle(), "the turn is in flight before the abort");
    let release = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        gate.add_permits(1);
    });
    session.abort().await;
    let _ = release.await;
    let _ = prompt.await;
    session.wait_for_idle().await;

    let mut viewport = ChatViewport::new();
    let mut count = 0;
    let mut settled_aborted = false;
    let mut aborted_message = false;
    while let Ok(event) = events.try_recv() {
        match &event {
            dpi_coding_agent::core::agent_session::AgentSessionEvent::AgentSettled { aborted } => {
                settled_aborted = *aborted;
            }
            dpi_coding_agent::core::agent_session::AgentSessionEvent::Agent {
                event: dpi_agent::AgentEvent::MessageEnd { message },
                ..
            } => {
                aborted_message |= message.as_assistant().is_some_and(|assistant| {
                    assistant.stop_reason == dpi_ai_core::StopReason::Aborted
                });
            }
            _ => {}
        }
        viewport.on_event(&event);
        count += 1;
    }
    drop(subscription);
    let rendered = viewport.render(80).join("\n");
    assert!(count > 0, "the run published events");
    // The abort line is drawn from an assistant message's stop reason and nowhere else: the original
    // prints it from `assistant-message.ts:249-255`, and prints nothing at all when the transport is
    // cancelled before it emits a message. A stray always-on "aborted" row would be a divergence.
    assert_eq!(
        rendered.contains("Operation aborted"),
        aborted_message,
        "the abort row appears exactly when a message ended aborted: {rendered}"
    );
    assert!(
        settled_aborted,
        "the settled event reports the abort: {rendered}"
    );
    assert!(session.is_idle(), "the session settled after the abort");
}

#[test]
fn cli_help_and_version_are_parsed_before_any_session_exists() {
    let help = dpi_coding_agent::cli::args::parse_args(&["--help".to_owned()]);
    assert_eq!(help.help, Some(true));
    let version = dpi_coding_agent::cli::args::parse_args(&["--version".to_owned()]);
    assert_eq!(version.version, Some(true));
    let page = dpi_coding_agent::cli::args::render_help(
        None,
        &dpi_coding_agent::cli::args::ArgsConfig::defaults(),
        dpi_coding_agent::modes::diagnostics_stderr::ColorSupport::None,
    );
    assert!(page.starts_with("dpi - AI coding assistant"));
    assert!(page.contains("--model <pattern>"));
}

/// A discovered theme file the schema refuses is reported, and never becomes an available theme.
///
/// This is what the startup listing's `[Theme conflicts]` block is built from: the loader records the
/// refusal as a warning that names the file and carries the validator's message, and only the themes
/// that passed are registered. The message is the original's, including TypeBox's eight-error cap, so a
/// theme with sixteen unknown colour keys reports the first eight.
#[tokio::test]
async fn a_discovered_invalid_theme_is_reported_and_not_activated() {
    use dpi_coding_agent::core::resource_loader::{
        DefaultResourceLoader, ResourceLoaderOptions, ResourceLoaderReloadOptions,
    };

    let root = std::env::temp_dir().join(format!(
        "dpi-interactive-invalid-theme-{}",
        std::process::id()
    ));
    let cwd = root.join("project");
    let agent_dir = root.join("agent");
    let themes_dir = agent_dir.join("themes");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&cwd).expect("the project directory is creatable");
    std::fs::create_dir_all(&themes_dir).expect("the themes directory is creatable");

    // A whole valid theme, plus the same unknown keys the real `codex-slate` package theme carries.
    let mut document = include_str!("../assets/theme/dark.json")
        .replace("\"name\": \"dark\"", "\"name\": \"codex-slate\"");
    let extra: Vec<String> = [
        "link",
        "statusLineBg",
        "statusLineSep",
        "statusLineModel",
        "statusLinePath",
        "statusLineGitClean",
        "statusLineGitDirty",
        "statusLineContext",
        "statusLineSpend",
        "statusLineStaged",
        "statusLineDirty",
        "statusLineUntracked",
        "statusLineOutput",
        "statusLineCost",
        "statusLineSubagents",
        "pythonMode",
    ]
    .iter()
    .map(|name| format!("\"{name}\": \"#ffffff\",\n"))
    .collect();
    document = document.replacen(
        "\"colors\": {",
        &format!("\"colors\": {{\n{}", extra.concat()),
        1,
    );
    let theme_path = themes_dir.join("codex-slate.json");
    std::fs::write(&theme_path, document).expect("the theme is writable");
    let theme_path = theme_path.to_string_lossy().into_owned();

    let mut options = ResourceLoaderOptions::new(
        cwd.to_str().expect("a utf-8 cwd"),
        agent_dir.to_str().expect("a utf-8 agent dir"),
    );
    options.no_extensions = true;
    options.no_skills = true;
    options.no_prompt_templates = true;
    options.no_context_files = true;
    let mut loader = DefaultResourceLoader::new(options);
    loader
        .reload(&ResourceLoaderReloadOptions::default())
        .await
        .expect("the loader reloads");

    assert!(
        loader
            .themes()
            .iter()
            .all(|theme| theme.name() != Some("codex-slate")),
        "a refused theme is not registered: {:?}",
        loader.themes().iter().map(|t| t.name()).collect::<Vec<_>>()
    );
    let diagnostics = loader.theme_diagnostics();
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    let diagnostic = &diagnostics[0];
    assert_eq!(diagnostic.path.as_deref(), Some(theme_path.as_str()));
    assert_eq!(diagnostic.level, dpi_coding_agent::DiagnosticLevel::Warning);
    let expected = format!(
        "Invalid theme \"{theme_path}\":\n\n\nOther errors:\n  - /colors/link: schema is false\n  - /colors/statusLineBg: schema is false\n  - /colors/statusLineSep: schema is false\n  - /colors/statusLineModel: schema is false\n  - /colors/statusLinePath: schema is false\n  - /colors/statusLineGitClean: schema is false\n  - /colors/statusLineGitDirty: schema is false\n  - /colors/statusLineContext: schema is false"
    );
    assert_eq!(diagnostic.message, expected);

    let _ = std::fs::remove_dir_all(&root);
}
